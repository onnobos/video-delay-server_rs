use bytes::Bytes;
use std::sync::Arc;
use std::time::{Duration, Instant};
use video_delay_server::pipeline::ring_buffer::{
    CvOverlayPayload, EncodedFrame, GopRingBuffer, OverlayBox, ViewerCursor, ViewerMode,
};

fn make_frame(seq: u64, pts_us: i64, is_keyframe: bool, payload_len: usize) -> Arc<EncodedFrame> {
    Arc::new(EncodedFrame {
        seq,
        pts_us,
        capture_unix_ms: 1_764_328_200_000 + (pts_us / 1000) as u64,
        is_keyframe,
        width: 1280,
        height: 720,
        nalu_len_size: 4,
        sps: if is_keyframe {
            Some(Bytes::from_static(&[0x67, 0x42, 0xe0, 0x1f]))
        } else {
            None
        },
        pps: if is_keyframe {
            Some(Bytes::from_static(&[0x68, 0xce, 0x3c, 0x80]))
        } else {
            None
        },
        avcc_data: Bytes::from(vec![0x00, 0x00, 0x00, 0x04, 0x65, 0x88, 0x84, 0x21].into_iter().cycle().take(payload_len).collect::<Vec<u8>>()),
        camera_name: Arc::from("TestCam"),
        measured_fps: 30.0,
    })
}

#[test]
fn whole_gop_eviction_and_byte_cap() {
    // 10-frame GOPs, max 25 frames, byte cap 1 MB
    let mut rb = GopRingBuffer::new(1, 25, 1024 * 1024);
    for seq in 1..=45 {
        let is_idr = (seq - 1) % 10 == 0;
        rb.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 128));
    }

    // After evicting whole 10-frame GOPs, front must be an IDR keyframe
    assert!(rb.len() <= 25);
    let clip = rb.export_last_seconds(10);
    assert!(!clip.is_empty());
    assert!(clip[0].is_keyframe, "Front of evicted ring buffer must start on IDR");

    // Byte cap test: 1000-byte frames with 4MB min cap -> wait, constructor clamps min 4MB,
    // so push large frames to verify byte cap triggers whole-GOP eviction cleanly.
    let mut rb_bytes = GopRingBuffer::new(1, 7200, 4 * 1024 * 1024);
    for seq in 1..=30 {
        let is_idr = (seq - 1) % 5 == 0;
        rb_bytes.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 300_000));
    }
    assert!(rb_bytes.total_bytes() <= 4 * 1024 * 1024);
    let snap = rb_bytes.gop_slice_for_snapshot(false).0;
    assert!(!snap.is_empty());
    assert!(snap[0].is_keyframe);
}

#[test]
fn warmup_buffering_and_delay_snap_to_idr() {
    let mut rb = GopRingBuffer::new(3, 3600, 64 * 1024 * 1024);
    // Push 2 seconds of 30fps video (60 frames, GOP=15) -> less than 3s delay -> buffering=true
    for seq in 1..=60 {
        let is_idr = (seq - 1) % 15 == 0;
        rb.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 64));
    }
    let pf_warm = rb.step_playhead().expect("warmup playhead");
    assert!(pf_warm.buffering, "Should report buffering=true during warmup");
    assert!(pf_warm.frame.is_keyframe);

    // Push up to 10 seconds (300 frames)
    for seq in 61..=300 {
        let is_idr = (seq - 1) % 15 == 0;
        rb.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 64));
    }
    let pf_ready = rb.step_playhead().expect("ready playhead");
    assert!(!pf_ready.buffering);

    // Change delay from 3s -> 7s and verify playhead snaps directly to an IDR keyframe
    rb.set_delay(7);
    let pf_snapped = rb.step_playhead().expect("snapped playhead");
    assert!(pf_snapped.frame.is_keyframe, "Delay jump must snap to IDR");
    assert!(!pf_snapped.annexb_data.is_empty(), "Annex-B converted on playhead emit");
}

#[test]
fn pause_eviction_clamp_and_cv_carry_forward() {
    let mut rb = GopRingBuffer::new(1, 45, 64 * 1024 * 1024);
    for seq in 1..=60 {
        let is_idr = (seq - 1) % 15 == 0;
        rb.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 64));
    }

    // Attach CV overlay on seq 16 (raw tap frame) -> carried forward onto playhead seq >= 16
    rb.attach_cv_overlay(
        16,
        1_764_328_200_000 + 15 * 33,
        Arc::new(CvOverlayPayload {
            source_plugin: "yolo_test".into(),
            boxes: vec![OverlayBox {
                label: "person".into(),
                confidence: 0.95,
                x: 0.1,
                y: 0.2,
                w: 0.3,
                h: 0.4,
                color: "#22c55e".into(),
            }],
            skeletons: vec![],
        }),
    );

    let pf = rb.step_playhead().unwrap();
    assert!(!pf.buffering);
    assert!(pf.cv_overlay.is_some(), "CV overlay should carry forward within TTL");

    // Pause, push 90 more frames so old paused_seq gets evicted, then resume cleanly
    rb.pause();
    assert!(rb.is_paused());
    for seq in 61..=150 {
        let is_idr = (seq - 1) % 15 == 0;
        rb.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 64));
    }
    rb.resume();
    let resumed = rb.step_playhead().expect("resumed playhead after eviction");
    assert!(resumed.frame.is_keyframe, "Resume after eviction clamps to surviving IDR");
}

#[test]
fn export_last_seconds_starts_on_idr() {
    let mut rb = GopRingBuffer::new(2, 3600, 64 * 1024 * 1024);
    for seq in 1..=180 {
        let is_idr = (seq - 1) % 15 == 0;
        rb.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 128));
    }
    let slice = rb.export_last_seconds(3);
    assert!(slice.len() >= 90);
    assert!(slice[0].is_keyframe);
    assert!(slice[0].sps.is_some());
    assert!(slice[0].pps.is_some());
}

#[test]
fn per_viewer_dvr_seek_slowmo_and_window_export() {
    let mut rb = GopRingBuffer::new(2, 3600, 64 * 1024 * 1024);
    for seq in 1..=180 {
        let is_idr = (seq - 1) % 15 == 0;
        rb.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 128));
    }

    let pf = rb.step_playhead().unwrap();
    assert_eq!(pf.duration_us, 33_333);

    // Seek backward 3s from seq 120 -> snaps cleanly to IDR
    let mut cursor = ViewerCursor::new();
    let seeked = rb.seek_viewer_relative(&mut cursor, -3, 120).expect("seeked IDR");
    assert!(seeked.frame.is_keyframe);
    assert!(seeked.frame.seq < 120);
    assert_eq!(cursor.mode, ViewerMode::Playback { speed: 1.0 });

    // Switch to 0.25x slow-motion -> scaled duration should be ~133ms (>100ms)
    cursor.mode = ViewerMode::Playback { speed: 0.25 };
    cursor.last_step_instant = Instant::now() - Duration::from_millis(200);
    let slow_frame = rb.step_viewer(&mut cursor).expect("0.25x slow-mo frame");
    assert!(slow_frame.duration_us >= 120_000);

    // Step backward 1 frame -> returns enclosing GOP ending on target_seq and pauses
    let seq_before = cursor.current_seq;
    let step_back = rb.step_viewer_frames(&mut cursor, -1, seq_before);
    assert!(!step_back.is_empty());
    assert!(step_back[0].frame.is_keyframe);
    assert_eq!(cursor.mode, ViewerMode::Paused);
    assert_eq!(cursor.current_seq, seq_before - 1);

    // Export window ending at seq 90 for 2s -> ends at seq 90 and starts on IDR
    let win = rb.export_window(Some(90), 2);
    assert!(!win.is_empty());
    assert!(win[0].is_keyframe);
    assert_eq!(win.last().unwrap().seq, 90);
}

#[test]
fn lazy_annexb_selection_and_drift_sign() {
    let mut rb = GopRingBuffer::new(1, 3600, 64 * 1024 * 1024);
    for seq in 1..=90 {
        let is_idr = (seq - 1) % 15 == 0;
        rb.push(make_frame(seq, (seq as i64 - 1) * 33_333, is_idr, 128));
    }

    let sel_no_annexb = rb.select_playhead().expect("initial select");
    let pf_skipped = sel_no_annexb.into_playhead_frame(false);
    assert!(pf_skipped.annexb_data.is_empty(), "Annex-B skipped when not needed");

    let sel_with_annexb = rb.select_playhead().expect("next select");
    assert!(sel_with_annexb.drift_us >= 0, "Normal step drift stays bounded and non-negative");
    let pf_built = sel_with_annexb.into_playhead_frame(true);
    assert!(!pf_built.annexb_data.is_empty(), "Annex-B built when needed");

    // Simulate camera running slightly ahead/behind after emitting frame seq
    rb.push(make_frame(91, 90 * 33_333, true, 128));
    rb.push(make_frame(92, 91 * 33_333 + 120_000, false, 128));
    let behind = rb.select_playhead().expect("behind select");
    assert!(behind.drift_us > 0, "Falling behind target delay yields positive drift_us");
}
