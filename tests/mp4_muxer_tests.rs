use bytes::Bytes;
use mp4::Mp4Reader;
use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::YUVBuffer;
use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;
use video_delay_server::capture::annexb_to_avcc;
use video_delay_server::pipeline::mp4_muxer::{
    render_snapshot_jpeg, write_clip_instant, Mp4RecorderHandle, SnapshotOverlayInfo,
};
use video_delay_server::pipeline::ring_buffer::{CvOverlayPayload, EncodedFrame, OverlayBox};

fn generate_real_h264_frames(count: usize, width: usize, height: usize) -> Vec<Arc<EncodedFrame>> {
    let config = EncoderConfig::new()
        .max_frame_rate(30.0)
        .set_bitrate_bps(1_500_000);
    let mut encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
        .expect("openh264 encoder");

    let mut yuv = vec![128u8; width * height * 3 / 2];
    let mut cached_sps: Option<Bytes> = None;
    let mut cached_pps: Option<Bytes> = None;
    let mut out = Vec::with_capacity(count);

    for i in 0..count {
        if i % 15 == 0 {
            encoder.force_intra_frame();
        }
        // Vary Y plane slightly per frame
        let y_val = (40 + (i * 5) % 160) as u8;
        yuv[..width * height].fill(y_val);
        let yuv_buf = YUVBuffer::from_vec(yuv.clone(), width, height);
        let bs = encoder.encode(&yuv_buf).expect("encode");
        let (avcc, sps, pps, mut is_key) = annexb_to_avcc(&bs.to_vec());
        if sps.is_some() {
            cached_sps = sps;
        }
        if pps.is_some() {
            cached_pps = pps;
        }
        if i == 0 {
            is_key = true;
        }
        out.push(Arc::new(EncodedFrame {
            seq: (i + 1) as u64,
            pts_us: (i as i64) * 33_333,
            capture_unix_ms: 1_764_328_200_000 + (i as u64) * 33,
            is_keyframe: is_key,
            width: width as u32,
            height: height as u32,
            nalu_len_size: 4,
            sps: if is_key { cached_sps.clone() } else { None },
            pps: if is_key { cached_pps.clone() } else { None },
            avcc_data: avcc,
            camera_name: Arc::from("TestCam"),
            measured_fps: 30.0,
        }));
    }
    out
}

#[test]
fn instant_clip_writes_valid_mp4_and_thumbnail() {
    let tmp = std::env::temp_dir().join(format!("vds_mp4_test_{}", std::process::id()));
    let rec_dir = tmp.join("recordings");
    let thumb_dir = tmp.join("thumbnails");
    let _ = std::fs::remove_dir_all(&tmp);

    let frames = generate_real_h264_frames(30, 320, 240);
    let info = write_clip_instant(&frames, &rec_dir, &thumb_dir, "clip", 30)
        .expect("write_clip_instant");

    assert_eq!(info.frame_count, 30);
    assert!(info.duration_seconds > 0.8);
    let mp4_path = rec_dir.join(&info.filename);
    assert!(mp4_path.exists());

    let thumb_name = format!("{}.jpg", info.filename.trim_end_matches(".mp4"));
    assert!(thumb_dir.join(&thumb_name).exists(), "Thumbnail JPEG must be generated");

    let file = File::open(&mp4_path).unwrap();
    let size = file.metadata().unwrap().len();
    let reader = Mp4Reader::read_header(BufReader::new(file), size).expect("valid MP4 header");
    assert_eq!(reader.tracks().len(), 1);
    assert_eq!(reader.sample_count(1).unwrap(), 30);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn recorder_cleans_up_zero_frame_file_and_renders_snapshot() {
    let tmp = std::env::temp_dir().join(format!("vds_rec_test_{}", std::process::id()));
    let rec_dir = tmp.join("recordings");
    let thumb_dir = tmp.join("thumbnails");
    let _ = std::fs::remove_dir_all(&tmp);

    let handle = Mp4RecorderHandle::start(&rec_dir, &thumb_dir, 30, "empty").unwrap();
    let empty_path = handle.path.clone();
    let res = handle.stop().await.unwrap();
    assert!(res.is_none());
    assert!(!empty_path.exists(), "0-frame MP4 file must be deleted on stop");

    // Snapshot test with burn_overlays=true
    let frames = generate_real_h264_frames(5, 320, 240);
    let ov = SnapshotOverlayInfo {
        timestamp_ms: 1_764_328_200_123,
        fps: 30.0,
        camera_name: "TestCam".into(),
        show_timestamp: true,
        show_fps: true,
        show_camera_name: true,
        show_cv_overlays: true,
        cv: Some(Arc::new(CvOverlayPayload {
            source_plugin: "test".into(),
            boxes: vec![OverlayBox {
                label: "box".into(),
                confidence: 0.9,
                x: 0.2,
                y: 0.2,
                w: 0.4,
                h: 0.4,
                color: "#22c55e".into(),
            }],
            skeletons: vec![],
        })),
    };
    let jpeg = render_snapshot_jpeg(&frames, Some(&ov), true).expect("snapshot JPEG");
    assert!(jpeg.starts_with(&[0xFF, 0xD8]), "Output must be a valid JPEG");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn snapshot_renders_15_frame_gop_with_final_frame_rgb_only() {
    let frames = generate_real_h264_frames(15, 320, 240);
    let jpeg = render_snapshot_jpeg(&frames, None, false).expect("15-frame GOP snapshot");
    assert!(jpeg.starts_with(&[0xFF, 0xD8]) && jpeg.len() > 500);
}
