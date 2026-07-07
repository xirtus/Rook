//! Real-weights smoke test. Skips unless yolov8n.onnx and the bus.jpg
//! fixture exist under the app models dir (see rook-jobs `models_dir`).

use std::path::PathBuf;
use std::process::Command;

use rook_models::{YoloModel, YOLO_INPUT_SIZE};

fn app_models_dir() -> PathBuf {
    dirs_path().join("gausian_native").join("models")
}

fn dirs_path() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").expect("HOME set")).join(".local/share")
        })
}

#[test]
fn yolov8n_detects_people_and_bus_in_fixture() {
    let model_path = app_models_dir().join("object_detection/yolov8n.onnx");
    let fixture = app_models_dir().join("fixtures/bus.jpg");
    if !model_path.is_file() || !fixture.is_file() {
        eprintln!("skipping: model or fixture missing");
        return;
    }

    // Letterbox the fixture to 640×640 raw RGB via ffmpeg.
    let out = Command::new("ffmpeg")
        .arg("-i")
        .arg(&fixture)
        .args(["-vframes", "1", "-vf"])
        .arg(format!(
            "scale={s}:{s}:force_original_aspect_ratio=decrease,pad={s}:{s}:(ow-iw)/2:(oh-ih)/2:color=0x727272",
            s = YOLO_INPUT_SIZE
        ))
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .expect("run ffmpeg");
    assert!(out.status.success());
    let rgb = &out.stdout[..(YOLO_INPUT_SIZE * YOLO_INPUT_SIZE * 3) as usize];

    let mut model = YoloModel::load(&model_path).expect("load yolov8n");
    let detections = model.detect(rgb, 810, 1080).expect("inference");

    let people = detections.iter().filter(|d| d.class_name == "person").count();
    let buses = detections.iter().filter(|d| d.class_name == "bus").count();
    assert!(people >= 3, "expected ≥3 people, got {people}: {detections:?}");
    assert!(buses >= 1, "expected a bus, got {buses}");

    // Boxes are normalized into the source frame.
    for d in &detections {
        let (x, y, w, h) = d.box_normalized;
        assert!(x >= 0.0 && y >= 0.0 && x + w <= 1.0 + 1e-3 && y + h <= 1.0 + 1e-3);
    }
}
