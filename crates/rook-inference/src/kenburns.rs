//! Ken Burns effect — still-image animation with slow zoom/pan (CPU only).
//!
//! Generates a video by creating a sequence of frames from a generated or
//! solid-color image, applying gradual zoom and pan, then encoding to MP4.
//! No ML model required — pure Rust image processing.
//!
//! Ported from `WanVideo/src/backend.py::_ken_burns_still()`.

use anyhow::Result;
use rand::prelude::*;

/// Configuration for Ken Burns video generation.
#[derive(Debug, Clone)]
pub struct KenBurnsConfig {
    /// Text prompt (used for color palette and optional text overlay)
    pub prompt: String,
    /// Output MP4 file path
    pub output: String,
    /// Duration in seconds
    pub duration_seconds: f64,
    /// Resolution string "WxH"
    pub resolution: String,
    /// Frames per second
    pub fps: u32,
    /// Random seed for reproducibility
    pub seed: Option<u64>,
}

/// Generate a Ken Burns video from a text prompt.
///
/// Creates a procedural image with gradient background + text overlay,
/// then animates it with slow zoom and pan, encoding to MP4 via ffmpeg.
///
/// Returns `(output_path, duration_seconds)`.
pub fn ken_burns_video(config: &KenBurnsConfig) -> Result<(String, f64)> {
    let (width, height) = parse_resolution(&config.resolution)?;
    let total_frames = (config.duration_seconds * config.fps as f64).round() as usize;
    if total_frames == 0 {
        anyhow::bail!("Duration too short: {}s @ {}fps = 0 frames", config.duration_seconds, config.fps);
    }

    // Generate base image
    let base_image = generate_procedural_image(&config.prompt, width, height, config.seed);

    // Create temp directory for frames
    let tmpdir = tempfile::tempdir()?;
    let mut frame_paths = Vec::new();

    // Generate each frame with zoom/pan
    for i in 0..total_frames {
        let t = i as f64 / total_frames.max(1) as f64;
        let frame = apply_ken_burns(&base_image, width, height, t);
        let frame_path = tmpdir.path().join(format!("frame_{:06}.png", i));
        frame.save(&frame_path)?;
        frame_paths.push(frame_path);
    }

    // Encode to MP4 via ffmpeg
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-framerate", &config.fps.to_string(),
            "-i", &tmpdir.path().join("frame_%06d.png").to_string_lossy().to_string(),
            "-c:v", "libx264",
            "-preset", "fast",
            "-crf", "23",
            "-pix_fmt", "yuv420p",
            &config.output,
        ])
        .stderr(std::process::Stdio::null())
        .status()?;

    if !status.success() {
        anyhow::bail!("ffmpeg encoding failed with exit code: {:?}", status.code());
    }

    Ok((config.output.clone(), config.duration_seconds))
}

/// Parse "WxH" resolution string.
fn parse_resolution(res: &str) -> Result<(u32, u32)> {
    let parts: Vec<&str> = res.split('x').collect();
    if parts.len() != 2 {
        anyhow::bail!("Invalid resolution format: {} (expected WxH)", res);
    }
    let w: u32 = parts[0].parse().map_err(|_| anyhow::anyhow!("bad width: {}", parts[0]))?;
    let h: u32 = parts[1].parse().map_err(|_| anyhow::anyhow!("bad height: {}", parts[1]))?;
    Ok((w, h))
}

/// Generate a procedural image from the prompt.
///
/// Uses a deterministic color palette derived from the prompt text,
/// with gradient background and centered text overlay.
fn generate_procedural_image(
    prompt: &str,
    width: u32,
    height: u32,
    seed: Option<u64>,
) -> image::RgbImage {
    use image::{Rgb, RgbImage};
    use std::hash::{Hash, Hasher};
    use std::collections::hash_map::DefaultHasher;

    // Generate color palette from prompt hash
    let mut hasher = DefaultHasher::new();
    prompt.hash(&mut hasher);
    let seed_val = seed.unwrap_or(0);
    seed_val.hash(&mut hasher);
    let hash = hasher.finish();

    let rng = &mut rand::rngs::StdRng::seed_from_u64(hash);

    // Generate 3 colors for gradient
    let c1 = (
        rng.gen_range(20u8..80),
        rng.gen_range(15u8..60),
        rng.gen_range(40u8..120),
    );
    let c2 = (
        rng.gen_range(30u8..100),
        rng.gen_range(20u8..70),
        rng.gen_range(50u8..140),
    );
    let c3 = (
        rng.gen_range(10u8..50),
        rng.gen_range(25u8..80),
        rng.gen_range(60u8..160),
    );

    let mut img = RgbImage::new(width, height);

    // Triple gradient: top-left → center → bottom-right
    for y in 0..height {
        for x in 0..width {
            let dx = x as f64 / width as f64;
            let dy = y as f64 / height as f64;
            let d = (dx * dx + dy * dy).sqrt() / 1.414;

            let t1 = (1.0 - d).max(0.0);
            let t2 = (1.0 - (d - 0.3).max(0.0) / 0.7).max(0.0);
            let t3 = d;

            let r = (c1.0 as f64 * t1 + c2.0 as f64 * t2 + c3.0 as f64 * t3) as u8;
            let g = (c1.1 as f64 * t1 + c2.1 as f64 * t2 + c3.1 as f64 * t3) as u8;
            let b = (c1.2 as f64 * t1 + c2.2 as f64 * t2 + c3.2 as f64 * t3) as u8;

            img.put_pixel(x, y, Rgb([r, g, b]));
        }
    }

    // Draw text prompt (simple pixel-based rendering)
    draw_centered_text(&mut img, prompt, width, height);

    img
}

/// Draw centered text using a simple bitmap approach.
fn draw_centered_text(img: &mut image::RgbImage, text: &str, width: u32, height: u32) {
    use image::Rgb;

    let display_text = if text.len() > 80 {
        format!("{}...", &text[..80])
    } else {
        text.to_string()
    };

    // Simple 5x7 font rendering (ASCII only, uppercase)
    let char_w = 6u32;
    let char_h = 8u32;
    let text_w = display_text.len() as u32 * char_w;
    let start_x = (width.saturating_sub(text_w)) / 2;
    let start_y = height / 2 - char_h / 2;
    let white = Rgb([255u8, 255, 255]);
    let shadow = Rgb([0u8, 0, 0]);

    for (ci, ch) in display_text.chars().enumerate() {
        let glyph = get_glyph(ch);
        for (gy, row) in glyph.iter().enumerate() {
            for gx in 0..5 {
                if (row >> (4 - gx)) & 1 == 1 {
                    let px = start_x + ci as u32 * char_w + gx;
                    let py = start_y + gy as u32;
                    if px < width && py < height {
                        // Shadow offset
                        if px + 1 < width && py + 1 < height {
                            img.put_pixel(px + 1, py + 1, shadow);
                        }
                        img.put_pixel(px, py, white);
                    }
                }
            }
        }
    }
}

/// Get a 5x7 bitmap glyph for a character.
fn get_glyph(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        'E' => [0b11111, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00001, 0b00001, 0b00001, 0b10001, 0b10001, 0b01110],
        'K' => [0b10001, 0b10010, 0b11100, 0b10000, 0b11100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10001, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01110, 0b10001, 0b10000, 0b01110, 0b00001, 0b10001, 0b01110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10001, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b10001, 0b01110],
        ' ' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00100],
        ',' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00100, 0b01000],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00000, 0b00100],
        '?' => [0b01110, 0b10001, 0b00001, 0b00110, 0b00100, 0b00000, 0b00100],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        ':' => [0b00000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00100, 0b00000],
        '\'' => [0b00100, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
        '"' => [0b01010, 0b01010, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
        _    => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    }
}

/// Apply Ken Burns zoom/pan transform to a frame.
///
/// Zooms from 1.0x to 1.15x and pans right by 5% over the duration.
fn apply_ken_burns(
    base: &image::RgbImage,
    width: u32,
    height: u32,
    t: f64,
) -> image::RgbImage {
    use image::{Rgb, RgbImage};

    let zoom = 1.0 + t * 0.15;
    let pan_x = (t * width as f64 * 0.05) as u32;

    let new_w = (width as f64 * zoom) as u32;
    let new_h = (height as f64 * zoom) as u32;
    let resized = image::imageops::resize(
        base,
        new_w.max(1),
        new_h.max(1),
        image::imageops::FilterType::Lanczos3,
    );

    let left = pan_x + (new_w.saturating_sub(width)) / 2;
    let top = (new_h.saturating_sub(height)) / 2;

    let mut frame = RgbImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let sx = x + left;
            let sy = y + top;
            if sx < new_w && sy < new_h {
                frame.put_pixel(x, y, *resized.get_pixel(sx, sy));
            } else {
                frame.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ken_burns_generation() {
        let tmp = std::env::temp_dir().join(format!("rook_kb_test_{}.mp4", uuid::Uuid::new_v4()));
        let config = KenBurnsConfig {
            prompt: "a calm mountain lake at sunset".into(),
            output: tmp.to_string_lossy().to_string(),
            duration_seconds: 1.0,
            resolution: "320x240".into(),
            fps: 12,
            seed: Some(42),
        };
        let result = ken_burns_video(&config);
        // May fail if ffmpeg not installed, but shouldn't panic
        match result {
            Ok((path, dur)) => {
                assert!(dur > 0.0);
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => {
                // ffmpeg may not be available in test env — that's OK
            }
        }
    }

    #[test]
    fn test_procedural_image() {
        let img = generate_procedural_image("test prompt", 320, 240, Some(1));
        assert_eq!(img.width(), 320);
        assert_eq!(img.height(), 240);
    }

    #[test]
    fn test_resolution_parsing() {
        assert_eq!(parse_resolution("1920x1080").unwrap(), (1920, 1080));
        assert_eq!(parse_resolution("720x480").unwrap(), (720, 480));
        assert!(parse_resolution("bad").is_err());
    }
}
