use parking_lot::Mutex;
use serde::Serialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

#[derive(Debug, Clone, Serialize)]
pub struct FrameHealthSummary {
    pub cap_fps: f32,
    pub tx_fps: f32,
    pub rtc_fps: f32,
    pub luma_mean: f32,
    pub is_black_frame: bool,
    pub is_frozen_frame: bool,
    pub dropped_frames: u64,
    pub total_captured: u64,
    pub ram_mb: f32,
}

struct FpsCounter {
    timestamps: VecDeque<Instant>,
}

impl FpsCounter {
    fn new() -> Self {
        Self {
            timestamps: VecDeque::with_capacity(128),
        }
    }

    fn record(&mut self) {
        let now = Instant::now();
        self.timestamps.push_back(now);
        self.prune(now);
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(Duration::from_secs(2)).unwrap_or(now);
        while let Some(&front) = self.timestamps.front() {
            if front < cutoff {
                self.timestamps.pop_front();
            } else {
                break;
            }
        }
    }

    fn fps(&mut self) -> f32 {
        let now = Instant::now();
        self.prune(now);
        if self.timestamps.len() < 2 {
            return 0.0;
        }
        let span = now
            .duration_since(*self.timestamps.front().unwrap())
            .as_secs_f32()
            .max(0.05);
        ((self.timestamps.len() - 1) as f32 / span).min(120.0)
    }
}

struct MetricsInner {
    cap_fps: FpsCounter,
    tx_fps: FpsCounter,
    rtc_fps: FpsCounter,
    luma_mean: f32,
    last_hash: u64,
    identical_hash_streak: u32,
    dropped_frames: u64,
    total_captured: u64,
    sys: System,
    pid: Pid,
    last_ram_check: Instant,
    cached_ram_mb: f32,
}

pub struct MetricsTracker {
    inner: Mutex<MetricsInner>,
}

impl Default for MetricsTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsTracker {
    pub fn new() -> Self {
        let pid = Pid::from_u32(std::process::id());
        let mut sys = System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            ProcessRefreshKind::new().with_memory(),
        );
        let ram = sys
            .process(pid)
            .map(|p| p.memory() as f32 / (1024.0 * 1024.0))
            .unwrap_or(0.0);

        Self {
            inner: Mutex::new(MetricsInner {
                cap_fps: FpsCounter::new(),
                tx_fps: FpsCounter::new(),
                rtc_fps: FpsCounter::new(),
                luma_mean: 128.0,
                last_hash: 0,
                identical_hash_streak: 0,
                dropped_frames: 0,
                total_captured: 0,
                sys,
                pid,
                last_ram_check: Instant::now(),
                cached_ram_mb: ram,
            }),
        }
    }

    pub fn record_capture(&self, luma_mean: f32, frame_hash: u64) -> f32 {
        let mut g = self.inner.lock();
        g.cap_fps.record();
        g.total_captured += 1;
        g.luma_mean = luma_mean;
        if frame_hash == g.last_hash && frame_hash != 0 {
            g.identical_hash_streak = g.identical_hash_streak.saturating_add(1);
        } else {
            g.last_hash = frame_hash;
            g.identical_hash_streak = 0;
        }
        g.cap_fps.fps()
    }

    pub fn record_tx(&self) {
        self.inner.lock().tx_fps.record();
    }

    pub fn record_rtc(&self) {
        self.inner.lock().rtc_fps.record();
    }

    pub fn record_drop(&self) {
        self.inner.lock().dropped_frames += 1;
    }

    pub fn summary(&self) -> FrameHealthSummary {
        let mut g = self.inner.lock();
        if g.last_ram_check.elapsed() >= Duration::from_secs(1) {
            let pid = g.pid;
            g.sys.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[pid]),
                ProcessRefreshKind::new().with_memory(),
            );
            if let Some(proc_info) = g.sys.process(pid) {
                g.cached_ram_mb = proc_info.memory() as f32 / (1024.0 * 1024.0);
            }
            g.last_ram_check = Instant::now();
        }

        let cap_fps = g.cap_fps.fps();
        let tx_fps = g.tx_fps.fps();
        let rtc_fps = g.rtc_fps.fps();

        FrameHealthSummary {
            cap_fps,
            tx_fps,
            rtc_fps,
            luma_mean: g.luma_mean,
            is_black_frame: g.total_captured > 10 && g.luma_mean < 6.0,
            is_frozen_frame: g.identical_hash_streak >= 180,
            dropped_frames: g.dropped_frames,
            total_captured: g.total_captured,
            ram_mb: (g.cached_ram_mb * 10.0).round() / 10.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_capture_returns_cap_fps() {
        let tracker = MetricsTracker::new();
        assert_eq!(tracker.record_capture(120.0, 1), 0.0);
        std::thread::sleep(Duration::from_millis(40));
        let fps = tracker.record_capture(120.0, 2);
        assert!(fps > 0.0 && fps <= 120.0, "expected valid fps, got {fps}");
    }
}
