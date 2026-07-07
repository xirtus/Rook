use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;
mod yuv_decode;
pub use yuv_decode::{best_decoder, decode_yuv_at, VideoDecoder, YuvFrame, YuvPixFmt};

#[derive(Debug, Error)]
pub enum ProbeError {
    #[error("ffprobe not found on PATH; please install FFmpeg (ffprobe)")]
    FfprobeMissing,
    #[error("ffprobe failed: {0}")]
    FfprobeFailed(String),
    #[error("parse error: {0}")]
    Parse(String),
}

#[derive(Debug, Clone, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    r_frame_rate: Option<String>,
    avg_frame_rate: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
    format_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct FfprobeJson {
    streams: Option<Vec<FfprobeStream>>,
    format: Option<FfprobeFormat>,
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps_num: Option<u32>,
    pub fps_den: Option<u32>,
    pub duration_seconds: Option<f64>,
    pub audio_channels: Option<u32>,
    pub sample_rate: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Image,
    Audio,
}

fn parse_rate(s: &str) -> Option<(u32, u32)> {
    let s = s.trim();
    if s == "0/0" || s == "0" || s.is_empty() {
        return None;
    }
    if let Some((a, b)) = s.split_once('/') {
        let num = a.parse().ok()?;
        let den = b.parse().ok()?;
        if den == 0 {
            return None;
        }
        return Some((num, den));
    }
    // integer fallback
    let v: u32 = s.parse().ok()?;
    Some((v, 1))
}

pub fn probe_media(path: &Path) -> Result<MediaInfo, ProbeError> {
    let ffprobe = which::which("ffprobe").map_err(|_| ProbeError::FfprobeMissing)?;
    let path_str = path.to_string_lossy().to_string();
    let out = Command::new(ffprobe)
        .arg("-v")
        .arg("error")
        .arg("-show_format")
        .arg("-show_streams")
        .arg("-print_format")
        .arg("json")
        .arg(path_str)
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;
    if !out.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&out.stderr).into(),
        ));
    }
    let parsed: FfprobeJson =
        serde_json::from_slice(&out.stdout).map_err(|e| ProbeError::Parse(e.to_string()))?;

    let mut kind = MediaKind::Video;
    let mut width = None;
    let mut height = None;
    let mut fps = None;
    let mut audio_channels = None;
    let mut sample_rate = None;

    if let Some(streams) = &parsed.streams {
        for s in streams {
            match s.codec_type.as_deref() {
                Some("video") => {
                    kind = MediaKind::Video;
                    width = width.or(s.width);
                    height = height.or(s.height);
                    fps = fps
                        .or_else(|| s.avg_frame_rate.as_deref().and_then(parse_rate))
                        .or_else(|| s.r_frame_rate.as_deref().and_then(parse_rate));
                }
                Some("audio") => {
                    if kind != MediaKind::Video {
                        kind = MediaKind::Audio;
                    }
                    audio_channels = audio_channels.or(s.channels);
                    sample_rate =
                        sample_rate.or(s.sample_rate.as_deref().and_then(|x| x.parse().ok()));
                }
                Some("image") => {
                    if kind != MediaKind::Video {
                        kind = MediaKind::Image;
                    }
                    width = width.or(s.width);
                    height = height.or(s.height);
                }
                _ => {}
            }
        }
    }

    let duration_seconds = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(|d| d.parse().ok());

    let (fps_num, fps_den) = fps.map(|(n, d)| (Some(n), Some(d))).unwrap_or((None, None));

    Ok(MediaInfo {
        path: path.to_path_buf(),
        kind,
        width,
        height,
        fps_num,
        fps_den,
        duration_seconds,
        audio_channels,
        sample_rate,
    })
}

/// Generate proxy/transcode for media file
pub fn generate_proxy(
    input_path: &Path,
    output_path: &Path,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
) -> Result<(), ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-i")
        .arg(input_path)
        .arg("-vf")
        .arg(format!("scale={}:{}", width, height))
        .arg("-c:v")
        .arg("libx264")
        .arg("-b:v")
        .arg(format!("{}k", bitrate_kbps))
        .arg("-c:a")
        .arg("aac")
        .arg("-b:a")
        .arg("128k")
        .arg("-preset")
        .arg("fast")
        .arg("-y") // Overwrite output
        .arg(output_path)
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }

    Ok(())
}

/// Generate thumbnail from video at specific time
pub fn generate_thumbnail(
    input_path: &Path,
    output_path: &Path,
    time_seconds: f64,
    width: u32,
    height: u32,
) -> Result<(), ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-ss")
        .arg(format!("{:.3}", time_seconds))
        .arg("-i")
        .arg(input_path)
        .arg("-vframes")
        .arg("1")
        .arg("-vf")
        .arg(format!("scale={}:{}", width, height))
        .arg("-y") // Overwrite output
        .arg(output_path)
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }

    Ok(())
}

/// Generate audio waveform data
pub fn generate_waveform(input_path: &Path, samples: u32) -> Result<Vec<f32>, ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-i")
        .arg(input_path)
        .arg("-ac")
        .arg("1") // Mono
        .arg("-ar")
        .arg("8000") // 8kHz sample rate
        .arg("-f")
        .arg("f32le") // 32-bit float little-endian
        .arg("-")
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }

    // Convert raw audio data to waveform samples
    let audio_data = output.stdout;
    let mut waveform = Vec::new();
    let chunk_size = (audio_data.len() / 4) / samples as usize; // 4 bytes per f32

    for chunk_start in (0..audio_data.len()).step_by(chunk_size * 4) {
        let chunk_end = (chunk_start + chunk_size * 4).min(audio_data.len());
        let chunk = &audio_data[chunk_start..chunk_end];

        let mut max_amplitude = 0.0f32;
        for sample_bytes in chunk.chunks_exact(4) {
            if sample_bytes.len() == 4 {
                let sample = f32::from_le_bytes([
                    sample_bytes[0],
                    sample_bytes[1],
                    sample_bytes[2],
                    sample_bytes[3],
                ]);
                max_amplitude = max_amplitude.max(sample.abs());
            }
        }

        waveform.push(max_amplitude);
    }

    Ok(waveform)
}

/// Detect scene-change timestamps (seconds) using ffmpeg's scene filter.
///
/// Returns the presentation times of frames whose scene score exceeds
/// `threshold` (0.0–1.0; ~0.4 is a good default). The first frame of the
/// clip is never reported — callers treat 0.0 as the first shot start.
pub fn detect_scenes(input_path: &Path, threshold: f32) -> Result<Vec<f64>, ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    // ── Optimized: decode I-frames only, use scdet filter ──────────────
    // Strategy: decode only keyframes (I-frames) since scene cuts almost always
    // land on them. For 60fps H.264 with GOP ~120, this is 50× fewer frames.
    // The scdet filter computes a histogram-based scene-change score per frame
    // which is faster than pixel-diff and works on the keyframe stream.
    let output = Command::new(ffmpeg)
        .arg("-skip_frame")
        .arg("nokey") // only decode I-frames (keyframes)
        .arg("-i")
        .arg(input_path)
        .arg("-vf")
        .arg(format!(
            "scdet=t={threshold}:pass=1,metadata=print:file=-"
        ))
        .arg("-an")
        .arg("-vsync")
        .arg("0") // don't duplicate/drop
        .arg("-f")
        .arg("null")
        .arg("-")
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        // Fall back: if GPU decode unavailable or scdet filter missing,
        // try the original pixel-diff method on full frames
        return detect_scenes_fallback(input_path, threshold);
    }

    // Parse metadata output: frame:I ... lavfi.scd.score=0.82 ...
    // or: lavfi.scd.score=0.823423
    // Timestamps come from: pkt_pts_time=4.115
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = format!("{stdout}\n{stderr}");

    let mut timestamps = Vec::new();
    let mut current_time = 0.0f64;

    for line in combined.lines() {
        // Track current pts_time
        if let Some(rest) = line.strip_prefix("pkt_pts_time=") {
            if let Ok(t) = rest.trim().parse::<f64>() {
                current_time = t;
            }
        }
        // scene change score
        if let Some(rest) = line.strip_prefix("lavfi.scd.score=") {
            if let Ok(score) = rest.trim().parse::<f64>() {
                if score > threshold as f64 && current_time > 0.0 {
                    timestamps.push(current_time);
                }
            }
        }
    }

    timestamps.sort_by(|a, b| a.partial_cmp(b).unwrap());
    timestamps.dedup();
    Ok(timestamps)
}

/// Fallback: original pixel-difference method (full decode, slower).
fn detect_scenes_fallback(input_path: &Path, threshold: f32) -> Result<Vec<f64>, ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-i")
        .arg(input_path)
        .arg("-vf")
        .arg(format!("select=gt(scene\\,{threshold}),showinfo"))
        .arg("-an")
        .arg("-f")
        .arg("null")
        .arg("-")
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut timestamps = Vec::new();
    for line in stderr.lines() {
        if !line.contains("Parsed_showinfo") {
            continue;
        }
        let Some(idx) = line.find("pts_time:") else {
            continue;
        };
        let rest = &line[idx + "pts_time:".len()..];
        let token: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
            .collect();
        if let Ok(t) = token.parse::<f64>() {
            if t > 0.0 {
                timestamps.push(t);
            }
        }
    }
    timestamps.sort_by(|a, b| a.partial_cmp(b).unwrap());
    timestamps.dedup();
    Ok(timestamps)
}

/// Detect silent spans using ffmpeg's `silencedetect` filter.
///
/// Returns `(start_s, end_s)` pairs for every span quieter than `noise_db`
/// (e.g. -35.0) lasting at least `min_duration_s`. A silence still open at
/// EOF is closed at the stream's end as reported by ffmpeg.
pub fn detect_silence(
    input_path: &Path,
    noise_db: f32,
    min_duration_s: f64,
) -> Result<Vec<(f64, f64)>, ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-i")
        .arg(input_path)
        .arg("-vn")
        .arg("-af")
        .arg(format!("silencedetect=noise={noise_db}dB:d={min_duration_s}"))
        .arg("-f")
        .arg("null")
        .arg("-")
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }

    // [silencedetect @ 0x...] silence_start: 1.0
    // [silencedetect @ 0x...] silence_end: 2.5 | silence_duration: 1.5
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut spans = Vec::new();
    let mut open_start: Option<f64> = None;
    let mut last_time = 0.0f64;
    for line in stderr.lines() {
        if let Some(v) = parse_field_after(line, "silence_start:") {
            open_start = Some(v);
        } else if let Some(v) = parse_field_after(line, "silence_end:") {
            if let Some(start) = open_start.take() {
                spans.push((start, v));
            }
            last_time = last_time.max(v);
        }
        // track stream end from "time=" progress lines for unclosed spans
        if let Some(idx) = line.rfind("time=") {
            let rest = &line[idx + 5..];
            if let Some(t) = parse_hms(rest) {
                last_time = last_time.max(t);
            }
        }
    }
    if let Some(start) = open_start {
        if last_time > start {
            spans.push((start, last_time));
        }
    }
    Ok(spans)
}

/// Momentary loudness samples from ffmpeg's `ebur128` filter:
/// `(time_s, momentary_lufs)` pairs at ~100ms intervals.
pub fn measure_loudness(input_path: &Path) -> Result<Vec<(f64, f64)>, ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-i")
        .arg(input_path)
        .arg("-vn")
        .arg("-af")
        .arg("ebur128")
        .arg("-f")
        .arg("null")
        .arg("-")
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }

    // [Parsed_ebur128_0 @ 0x...] t: 1.0      TARGET:-23 LUFS    M: -18.3 S: ...
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut samples = Vec::new();
    for line in stderr.lines() {
        if !line.contains("ebur128") {
            continue;
        }
        let (Some(t), Some(m)) = (
            parse_field_after(line, "t:"),
            parse_field_after(line, "M:"),
        ) else {
            continue;
        };
        if m.is_finite() {
            samples.push((t, m));
        }
    }
    Ok(samples)
}

/// Per-frame motion scores via ffmpeg's scene-score metadata:
/// `(pts_time_s, scene_score)` for every frame after the first. Score is
/// normalized inter-frame difference, 0.0 (identical) to 1.0 (full change).
pub fn measure_motion(input_path: &Path) -> Result<Vec<(f64, f64)>, ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-i")
        .arg(input_path)
        .arg("-vf")
        .arg("select='gte(scene,0)',metadata=print")
        .arg("-an")
        .arg("-f")
        .arg("null")
        .arg("-")
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }

    // [Parsed_metadata_1 @ ...] frame:1 pts:512 pts_time:0.0333
    // [Parsed_metadata_1 @ ...] lavfi.scene_score=0.000000
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut samples = Vec::new();
    let mut pending_time: Option<f64> = None;
    for line in stderr.lines() {
        if !line.contains("Parsed_metadata") {
            continue;
        }
        if let Some(t) = parse_field_after(line, "pts_time:") {
            pending_time = Some(t);
        } else if let Some(idx) = line.find("lavfi.scene_score=") {
            let score: f64 = line[idx + "lavfi.scene_score=".len()..]
                .trim()
                .parse()
                .unwrap_or(0.0);
            if let Some(t) = pending_time.take() {
                samples.push((t, score));
            }
        }
    }
    Ok(samples)
}

/// Extract one frame as raw RGB24 bytes (`width * height * 3`), scaled.
pub fn extract_frame_rgb(
    input_path: &Path,
    time_seconds: f64,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-ss")
        .arg(format!("{:.3}", time_seconds))
        .arg("-i")
        .arg(input_path)
        .arg("-vframes")
        .arg("1")
        .arg("-vf")
        .arg(format!("scale={width}:{height}"))
        .arg("-f")
        .arg("rawvideo")
        .arg("-pix_fmt")
        .arg("rgb24")
        .arg("-")
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    let expected = (width * height * 3) as usize;
    if !output.status.success() || output.stdout.len() < expected {
        return Err(ProbeError::FfprobeFailed(format!(
            "frame extraction produced {} of {expected} bytes: {}",
            output.stdout.len(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let mut data = output.stdout;
    data.truncate(expected);
    Ok(data)
}

/// Extract one frame letterboxed into a `size`×`size` square (aspect
/// preserved, centered, gray padding) as raw RGB24 bytes — the input format
/// YOLO-family detectors expect.
pub fn extract_frame_rgb_letterbox(
    input_path: &Path,
    time_seconds: f64,
    size: u32,
) -> Result<Vec<u8>, ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-ss")
        .arg(format!("{:.3}", time_seconds))
        .arg("-i")
        .arg(input_path)
        .arg("-vframes")
        .arg("1")
        .arg("-vf")
        .arg(format!(
            "scale={size}:{size}:force_original_aspect_ratio=decrease,\
             pad={size}:{size}:(ow-iw)/2:(oh-ih)/2:color=0x727272"
        ))
        .arg("-f")
        .arg("rawvideo")
        .arg("-pix_fmt")
        .arg("rgb24")
        .arg("-")
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    let expected = (size * size * 3) as usize;
    if !output.status.success() || output.stdout.len() < expected {
        return Err(ProbeError::FfprobeFailed(format!(
            "letterbox frame extraction produced {} of {expected} bytes: {}",
            output.stdout.len(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let mut data = output.stdout;
    data.truncate(expected);
    Ok(data)
}

/// Extract the audio track as 16 kHz mono WAV (whisper.cpp's input format).
pub fn extract_audio_wav16k(input_path: &Path, output_path: &Path) -> Result<(), ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let output = Command::new(ffmpeg)
        .arg("-i")
        .arg(input_path)
        .arg("-vn")
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("16000")
        .arg("-c:a")
        .arg("pcm_s16le")
        .arg("-y")
        .arg(output_path)
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }
    Ok(())
}

/// Parse the first float after `key` in an ffmpeg log line.
fn parse_field_after(line: &str, key: &str) -> Option<f64> {
    let idx = line.find(key)?;
    let rest = line[idx + key.len()..].trim_start();
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '+')
        .collect();
    token.parse().ok()
}

/// Parse ffmpeg's `HH:MM:SS.cc` progress timestamps into seconds.
fn parse_hms(s: &str) -> Option<f64> {
    let token: String = s
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ':' || *c == '.')
        .collect();
    let parts: Vec<&str> = token.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let sec: f64 = parts[2].parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// Export presets for different codecs
#[derive(Debug, Clone)]
pub struct ExportPreset {
    pub name: String,
    pub codec: String,
    pub container: String,
    pub video_bitrate: Option<u32>,
    pub audio_bitrate: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<(u32, u32)>,
    pub additional_args: Vec<String>,
}

impl ExportPreset {
    pub fn h264_1080p() -> Self {
        Self {
            name: "H.264 1080p".to_string(),
            codec: "libx264".to_string(),
            container: "mp4".to_string(),
            video_bitrate: Some(8000),
            audio_bitrate: Some(320),
            width: Some(1920),
            height: Some(1080),
            fps: Some((30, 1)),
            additional_args: vec!["-preset".to_string(), "medium".to_string()],
        }
    }

    pub fn h264_720p() -> Self {
        Self {
            name: "H.264 720p".to_string(),
            codec: "libx264".to_string(),
            container: "mp4".to_string(),
            video_bitrate: Some(4000),
            audio_bitrate: Some(320),
            width: Some(1280),
            height: Some(720),
            fps: Some((30, 1)),
            additional_args: vec!["-preset".to_string(), "medium".to_string()],
        }
    }

    pub fn av1_1080p() -> Self {
        Self {
            name: "AV1 1080p".to_string(),
            codec: "libsvtav1".to_string(),
            container: "mp4".to_string(),
            video_bitrate: Some(5000),
            audio_bitrate: Some(320),
            width: Some(1920),
            height: Some(1080),
            fps: Some((30, 1)),
            additional_args: vec!["-crf".to_string(), "28".to_string()],
        }
    }
}

/// Export video with given preset
pub fn export_video(
    input_path: &Path,
    output_path: &Path,
    preset: &ExportPreset,
) -> Result<(), ProbeError> {
    let ffmpeg = which::which("ffmpeg").map_err(|_| ProbeError::FfprobeMissing)?;

    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-i").arg(input_path);

    // Video codec
    cmd.arg("-c:v").arg(&preset.codec);

    // Video bitrate
    if let Some(bitrate) = preset.video_bitrate {
        cmd.arg("-b:v").arg(format!("{}k", bitrate));
    }

    // Resolution
    if let (Some(width), Some(height)) = (preset.width, preset.height) {
        cmd.arg("-vf").arg(format!("scale={}:{}", width, height));
    }

    // Frame rate
    if let Some((num, den)) = preset.fps {
        cmd.arg("-r").arg(format!("{}/{}", num, den));
    }

    // Audio codec and bitrate
    cmd.arg("-c:a").arg("aac");
    if let Some(audio_bitrate) = preset.audio_bitrate {
        cmd.arg("-b:a").arg(format!("{}k", audio_bitrate));
    }

    // Additional arguments
    for arg in &preset.additional_args {
        cmd.arg(arg);
    }

    // Output
    cmd.arg("-y").arg(output_path);

    let output = cmd
        .output()
        .map_err(|e| ProbeError::FfprobeFailed(e.to_string()))?;

    if !output.status.success() {
        return Err(ProbeError::FfprobeFailed(
            String::from_utf8_lossy(&output.stderr).into(),
        ));
    }

    Ok(())
}

/// Get available hardware encoders on the system
pub fn get_hardware_encoders() -> HashMap<String, Vec<String>> {
    let mut encoders = HashMap::new();

    if let Ok(ffmpeg) = which::which("ffmpeg") {
        if let Ok(output) = Command::new(ffmpeg).arg("-encoders").output() {
            let output_str = String::from_utf8_lossy(&output.stdout);

            // Parse available hardware encoders
            let mut h264_encoders = Vec::new();
            let mut hevc_encoders = Vec::new();
            let mut av1_encoders = Vec::new();

            for line in output_str.lines() {
                if line.contains("h264") {
                    if line.contains("videotoolbox") {
                        h264_encoders.push("h264_videotoolbox".to_string());
                    }
                    if line.contains("nvenc") {
                        h264_encoders.push("h264_nvenc".to_string());
                    }
                    if line.contains("qsv") {
                        h264_encoders.push("h264_qsv".to_string());
                    }
                    if line.contains("vaapi") {
                        h264_encoders.push("h264_vaapi".to_string());
                    }
                }

                if line.contains("hevc") || line.contains("h265") {
                    if line.contains("videotoolbox") {
                        hevc_encoders.push("hevc_videotoolbox".to_string());
                    }
                    if line.contains("nvenc") {
                        hevc_encoders.push("hevc_nvenc".to_string());
                    }
                    if line.contains("qsv") {
                        hevc_encoders.push("hevc_qsv".to_string());
                    }
                    if line.contains("vaapi") {
                        hevc_encoders.push("hevc_vaapi".to_string());
                    }
                }

                if line.contains("av1") {
                    if line.contains("nvenc") {
                        av1_encoders.push("av1_nvenc".to_string());
                    }
                    if line.contains("qsv") {
                        av1_encoders.push("av1_qsv".to_string());
                    }
                    if line.contains("vaapi") {
                        av1_encoders.push("av1_vaapi".to_string());
                    }
                }
            }

            if !h264_encoders.is_empty() {
                encoders.insert("H.264".to_string(), h264_encoders);
            }
            if !hevc_encoders.is_empty() {
                encoders.insert("HEVC".to_string(), hevc_encoders);
            }
            if !av1_encoders.is_empty() {
                encoders.insert("AV1".to_string(), av1_encoders);
            }
        }
    }

    encoders
}
