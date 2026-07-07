//! ONNX model adapters for the semantic analysis pipeline.
//!
//! First model family: YOLOv8 detection. The decode/NMS path is pure Rust
//! over raw tensors so it unit-tests without weights; [`YoloModel`] wraps
//! an `ort` session around it. Callers feed letterboxed RGB24 frames (see
//! `rook_media_io::extract_frame_rgb_letterbox`) and get detections mapped
//! back to normalized source coordinates.

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use ort::session::Session;
use ort::value::Tensor;

/// YOLOv8 expects square input at this size.
pub const YOLO_INPUT_SIZE: u32 = 640;
/// Default confidence threshold for keeping a detection.
pub const YOLO_CONF_THRESHOLD: f32 = 0.25;
/// IoU threshold for non-maximum suppression.
pub const YOLO_NMS_IOU: f32 = 0.45;

/// The 80 COCO class names, indexed by YOLO class id.
pub const COCO_CLASSES: [&str; 80] = [
    "person", "bicycle", "car", "motorcycle", "airplane", "bus", "train", "truck", "boat",
    "traffic light", "fire hydrant", "stop sign", "parking meter", "bench", "bird", "cat", "dog",
    "horse", "sheep", "cow", "elephant", "bear", "zebra", "giraffe", "backpack", "umbrella",
    "handbag", "tie", "suitcase", "frisbee", "skis", "snowboard", "sports ball", "kite",
    "baseball bat", "baseball glove", "skateboard", "surfboard", "tennis racket", "bottle",
    "wine glass", "cup", "fork", "knife", "spoon", "bowl", "banana", "apple", "sandwich",
    "orange", "broccoli", "carrot", "hot dog", "pizza", "donut", "cake", "chair", "couch",
    "potted plant", "bed", "dining table", "toilet", "tv", "laptop", "mouse", "remote",
    "keyboard", "cell phone", "microwave", "oven", "toaster", "sink", "refrigerator", "book",
    "clock", "vase", "scissors", "teddy bear", "hair drier", "toothbrush",
];

/// One detection, in both letterbox space (for cropping the inference
/// frame) and normalized source space (for downstream semantics).
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    pub class_id: usize,
    /// COCO class name (or `class_<id>` for non-COCO weights).
    pub class_name: String,
    pub confidence: f32,
    /// `(x1, y1, x2, y2)` in the letterboxed input image, pixels.
    pub box_letterbox: (f32, f32, f32, f32),
    /// `(x, y, w, h)` normalized 0–1 in the source frame.
    pub box_normalized: (f32, f32, f32, f32),
}

/// Raw decoded box before NMS, in letterbox pixel space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawDetection {
    pub class_id: usize,
    pub confidence: f32,
    /// `(x1, y1, x2, y2)` letterbox pixels.
    pub bbox: (f32, f32, f32, f32),
}

/// Decode a YOLOv8 output tensor laid out `[1, 4 + num_classes, anchors]`
/// (row-major over the last axis): rows 0–3 are cx/cy/w/h in input pixels,
/// remaining rows are per-class scores. Keeps the best class per anchor
/// when it clears `conf_threshold`.
pub fn decode_yolov8(
    output: &[f32],
    num_classes: usize,
    anchors: usize,
    conf_threshold: f32,
) -> Result<Vec<RawDetection>> {
    let rows = 4 + num_classes;
    if output.len() < rows * anchors {
        return Err(anyhow!(
            "output tensor too small: {} < {rows} * {anchors}",
            output.len()
        ));
    }
    let at = |row: usize, anchor: usize| output[row * anchors + anchor];

    let mut detections = Vec::new();
    for a in 0..anchors {
        let (mut best_class, mut best_score) = (0usize, 0f32);
        for c in 0..num_classes {
            let score = at(4 + c, a);
            if score > best_score {
                best_score = score;
                best_class = c;
            }
        }
        if best_score < conf_threshold {
            continue;
        }
        let (cx, cy, w, h) = (at(0, a), at(1, a), at(2, a), at(3, a));
        detections.push(RawDetection {
            class_id: best_class,
            confidence: best_score,
            bbox: (cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0),
        });
    }
    Ok(detections)
}

fn iou(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> f32 {
    let ix = (a.2.min(b.2) - a.0.max(b.0)).max(0.0);
    let iy = (a.3.min(b.3) - a.1.max(b.1)).max(0.0);
    let inter = ix * iy;
    let area_a = (a.2 - a.0).max(0.0) * (a.3 - a.1).max(0.0);
    let area_b = (b.2 - b.0).max(0.0) * (b.3 - b.1).max(0.0);
    let union = area_a + area_b - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Per-class non-maximum suppression: keeps the highest-confidence box of
/// every overlapping group.
pub fn nms(mut detections: Vec<RawDetection>, iou_threshold: f32) -> Vec<RawDetection> {
    detections.sort_by(|a, b| b.confidence.total_cmp(&a.confidence));
    let mut kept: Vec<RawDetection> = Vec::new();
    for det in detections {
        if kept
            .iter()
            .all(|k| k.class_id != det.class_id || iou(k.bbox, det.bbox) < iou_threshold)
        {
            kept.push(det);
        }
    }
    kept
}

/// Letterbox geometry for mapping boxes back to the source frame:
/// `(scale, pad_x, pad_y)` such that `src * scale + pad == letterbox`.
pub fn letterbox_params(src_w: u32, src_h: u32, input_size: u32) -> (f32, f32, f32) {
    let scale = (input_size as f32 / src_w as f32).min(input_size as f32 / src_h as f32);
    let pad_x = (input_size as f32 - src_w as f32 * scale) / 2.0;
    let pad_y = (input_size as f32 - src_h as f32 * scale) / 2.0;
    (scale, pad_x, pad_y)
}

/// Map a letterbox-space box back to normalized `(x, y, w, h)` in the
/// source frame, clamped to 0–1.
pub fn unletterbox_normalized(
    bbox: (f32, f32, f32, f32),
    src_w: u32,
    src_h: u32,
    input_size: u32,
) -> (f32, f32, f32, f32) {
    let (scale, pad_x, pad_y) = letterbox_params(src_w, src_h, input_size);
    let x1 = ((bbox.0 - pad_x) / scale / src_w as f32).clamp(0.0, 1.0);
    let y1 = ((bbox.1 - pad_y) / scale / src_h as f32).clamp(0.0, 1.0);
    let x2 = ((bbox.2 - pad_x) / scale / src_w as f32).clamp(0.0, 1.0);
    let y2 = ((bbox.3 - pad_y) / scale / src_h as f32).clamp(0.0, 1.0);
    (x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0))
}

/// A loaded YOLOv8 detection model.
pub struct YoloModel {
    session: Session,
    num_classes: usize,
}

impl YoloModel {
    /// Load ONNX weights from disk (COCO-class YOLOv8 export).
    pub fn load(path: &Path) -> Result<Self> {
        let session = Session::builder()
            .context("create ort session builder")?
            .commit_from_file(path)
            .with_context(|| format!("load ONNX model {}", path.display()))?;
        Ok(Self {
            session,
            num_classes: COCO_CLASSES.len(),
        })
    }

    /// Run detection on one letterboxed RGB24 frame
    /// (`YOLO_INPUT_SIZE`²×3 bytes). `src_w`/`src_h` are the original frame
    /// dimensions used to map boxes back to normalized source coordinates.
    pub fn detect(&mut self, rgb: &[u8], src_w: u32, src_h: u32) -> Result<Vec<Detection>> {
        let size = YOLO_INPUT_SIZE as usize;
        let expected = size * size * 3;
        if rgb.len() != expected {
            return Err(anyhow!("expected {expected} RGB bytes, got {}", rgb.len()));
        }

        // HWC u8 → CHW f32 / 255.
        let mut input = vec![0f32; 3 * size * size];
        for (i, px) in rgb.chunks_exact(3).enumerate() {
            input[i] = px[0] as f32 / 255.0;
            input[size * size + i] = px[1] as f32 / 255.0;
            input[2 * size * size + i] = px[2] as f32 / 255.0;
        }

        let tensor =
            Tensor::from_array(([1usize, 3, size, size], input)).context("build input tensor")?;
        let outputs = self
            .session
            .run(ort::inputs![tensor])
            .context("run YOLO inference")?;
        let (shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .context("extract YOLO output")?;

        // Expect [1, 4 + classes, anchors].
        let dims: Vec<usize> = shape.iter().map(|d| *d as usize).collect();
        if dims.len() != 3 || dims[1] != 4 + self.num_classes {
            return Err(anyhow!("unexpected YOLO output shape {dims:?}"));
        }
        let anchors = dims[2];

        let raw = decode_yolov8(data, self.num_classes, anchors, YOLO_CONF_THRESHOLD)?;
        let kept = nms(raw, YOLO_NMS_IOU);

        Ok(kept
            .into_iter()
            .map(|det| Detection {
                class_id: det.class_id,
                class_name: COCO_CLASSES
                    .get(det.class_id)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("class_{}", det.class_id)),
                confidence: det.confidence,
                box_letterbox: det.bbox,
                box_normalized: unletterbox_normalized(
                    det.bbox,
                    src_w,
                    src_h,
                    YOLO_INPUT_SIZE,
                ),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a `[1, 4+nc, anchors]` tensor with the given anchor columns:
    /// `(cx, cy, w, h, class_id, score)`.
    fn tensor(nc: usize, anchors: usize, cols: &[(f32, f32, f32, f32, usize, f32)]) -> Vec<f32> {
        let mut out = vec![0f32; (4 + nc) * anchors];
        for (a, &(cx, cy, w, h, class, score)) in cols.iter().enumerate() {
            out[a] = cx;
            out[anchors + a] = cy;
            out[2 * anchors + a] = w;
            out[3 * anchors + a] = h;
            out[(4 + class) * anchors + a] = score;
        }
        out
    }

    #[test]
    fn decode_keeps_best_class_above_threshold() {
        let data = tensor(
            3,
            4,
            &[
                (100.0, 100.0, 50.0, 40.0, 1, 0.9),
                (200.0, 200.0, 30.0, 30.0, 2, 0.1), // below threshold
                (300.0, 300.0, 20.0, 60.0, 0, 0.5),
                (0.0, 0.0, 0.0, 0.0, 0, 0.0),
            ],
        );
        let dets = decode_yolov8(&data, 3, 4, 0.25).unwrap();
        assert_eq!(dets.len(), 2);
        assert_eq!(dets[0].class_id, 1);
        assert_eq!(dets[0].bbox, (75.0, 80.0, 125.0, 120.0));
        assert_eq!(dets[1].class_id, 0);
        assert!(decode_yolov8(&data, 80, 8400, 0.25).is_err(), "size check");
    }

    #[test]
    fn nms_suppresses_overlapping_same_class_only() {
        let dets = vec![
            RawDetection { class_id: 0, confidence: 0.9, bbox: (0.0, 0.0, 100.0, 100.0) },
            RawDetection { class_id: 0, confidence: 0.8, bbox: (10.0, 10.0, 110.0, 110.0) }, // overlaps → dropped
            RawDetection { class_id: 1, confidence: 0.7, bbox: (5.0, 5.0, 105.0, 105.0) },   // other class → kept
            RawDetection { class_id: 0, confidence: 0.6, bbox: (300.0, 300.0, 400.0, 400.0) }, // far away → kept
        ];
        let kept = nms(dets, 0.45);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[0].confidence, 0.9);
        assert!(kept.iter().any(|d| d.class_id == 1));
        assert!(kept.iter().any(|d| d.bbox.0 == 300.0));
    }

    #[test]
    fn letterbox_roundtrip_maps_boxes_to_source() {
        // 1280×720 source into 640: scale 0.5, pad_y = (640-360)/2 = 140.
        let (scale, pad_x, pad_y) = letterbox_params(1280, 720, 640);
        assert_eq!((scale, pad_x, pad_y), (0.5, 0.0, 140.0));

        // Box covering source (320,180)–(960,540) → letterbox (160,230)–(480,410).
        let norm = unletterbox_normalized((160.0, 230.0, 480.0, 410.0), 1280, 720, 640);
        assert!((norm.0 - 0.25).abs() < 1e-5);
        assert!((norm.1 - 0.25).abs() < 1e-5);
        assert!((norm.2 - 0.5).abs() < 1e-5);
        assert!((norm.3 - 0.5).abs() < 1e-5);
    }
}
