//! # Rook Inference — Rust-native AI generation for Rook.
//!
//! Replaces the Python WanVideo/MusicGen/CogVideoX backends with pure Rust.
//!
//! ## Module map (status → capability)
//!
//! | Module            | Status      | Description                          |
//! |-------------------|-------------|--------------------------------------|
//! | `kenburns`        | ✅ Complete | Procedural Ken Burns video (CPU)     |
//! | `musicgen`        | ✅ Complete | Hybrid MusicGen: candle → procedural |
//! | `musicgen_candle` | ⚠️ Partial  | Real MusicGen transformer (weights)  |
//! | `flash_attn`      | ✅ Complete | Flash Attention 2 (pure Rust)        |
//! | `vram_fallback`   | ✅ Complete | VRAM-aware model dispatch chain      |
//! | `diffusion`       | ✅ Complete | Diffusion infra (scheduler, VAE, pipeline) |
//! | `wan_video`       | ⚠️ Partial  | Wan 2.2 T2V pipeline (DiT weights)   |
//! | `cog_video`       | ⚠️ Partial  | CogVideoX T2V/I2V pipeline (DiT weights) |
//!
//! ## Design
//! All generation functions return `(output_path, duration_seconds)` and write
//! the result to disk. The IPC layer imports generated files as assets.
//!
//! ## VRAM fallback chain
//! Video: CogVideoX 6B → 2B → Wan 2.2 → Pyramid Flow → Ken Burns
//! Audio: MusicGen Large → Medium → Small → Procedural Synth

pub mod flash_attn;
pub mod kenburns;
pub mod musicgen;
pub mod vram_fallback;
pub mod diffusion;
pub mod wan_video;
pub mod cog_video;
pub mod pyramid_flow;
pub mod dit_transformer;
pub mod lora;
pub mod i2v;

#[cfg(feature = "candle")]
pub mod musicgen_candle;

// ── Core building blocks ──────────────────────────────────────────────
pub use flash_attn::FlashAttentionConfig;
pub use kenburns::{KenBurnsConfig, ken_burns_video};

// ── Music generation ──────────────────────────────────────────────────
pub use musicgen::{MusicGenConfig, MusicGenStatus, music_gen_generate, musicgen_status};

// ── Video generation pipelines ────────────────────────────────────────
pub use wan_video::{WanVideoConfig, WanVideoPipeline, wan_video_generate, wan_video_status};
pub use cog_video::{CogVideoXConfig, CogVideoXModel, CogVideoXPipeline, cog_video_generate, cog_video_status};
pub use pyramid_flow::{PyramidFlowConfig, PyramidFlowPipeline, pyramid_flow_generate, pyramid_flow_status};

// ── I2V support ───────────────────────────────────────────────────────
pub use i2v::{I2VConfig, I2VPipeline, i2v_generate, ImageProcessor};

// ── Model architecture ────────────────────────────────────────────────
pub use dit_transformer::{
    DiTConfig, DiTModel, TextEncoder, TextEncoderType,
    RotaryEmbedding3D, adaln_modulate, dit_config_for, timestep_embedding,
};

// ── LoRA adapters ─────────────────────────────────────────────────────
pub use lora::{LoRAAdapter, LoRAStack, LoRAStackMetadata, scan_lora_directory};

// ── Model dispatch ────────────────────────────────────────────────────
pub use vram_fallback::{
    DispatchResult, GenerationType, ModelPrecision, ModelVariant,
    audio_models, can_run, dispatch, dispatch_audio, dispatch_video,
    max_batch_size, runnable_models, video_models,
};

// ── Diffusion infrastructure ──────────────────────────────────────────
pub use diffusion::{
    DiffusionConfig, DiffusionPipeline, GenerationResult,
    scheduler::{Scheduler, SchedulerConfig, SchedulerKind},
    vae::{VaeConfig, VideoVae, cog_vae_config, wan_vae_config},
};

use anyhow::Result;

/// GPU diagnostic info (same format as Python gpu_info()).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GpuInfo {
    pub cuda: bool,
    pub device: String,
    pub gpus: Vec<GpuDevice>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GpuDevice {
    pub index: usize,
    pub name: String,
    pub total_gb: f64,
    pub free_gb: f64,
    pub allocated_gb: f64,
}

/// Detect GPU availability and VRAM.
pub fn gpu_info() -> GpuInfo {
    // Check for CUDA via ort / environment
    let cuda_available = std::env::var("CUDA_VISIBLE_DEVICES").ok()
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        || cfg!(feature = "cuda");

    let mut gpus = Vec::new();
    if cuda_available {
        // Try to get GPU info from nvidia-smi or similar
        if let Ok(output) = std::process::Command::new("nvidia-smi")
            .args(["--query-gpu=index,name,memory.total,memory.free,memory.used",
                   "--format=csv,noheader,nounits"])
            .output()
        {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
                if parts.len() >= 5 {
                    gpus.push(GpuDevice {
                        index: parts[0].parse().unwrap_or(0),
                        name: parts[1].to_string(),
                        total_gb: parts[2].parse::<f64>().unwrap_or(0.0) / 1024.0,
                        free_gb: parts[3].parse::<f64>().unwrap_or(0.0) / 1024.0,
                        allocated_gb: parts[4].parse::<f64>().unwrap_or(0.0) / 1024.0,
                    });
                }
            }
        }
    }

    GpuInfo {
        cuda: cuda_available && !gpus.is_empty(),
        device: if cuda_available && !gpus.is_empty() { "cuda:0".into() } else { "cpu".into() },
        gpus,
    }
}

/// Get free VRAM in GB (largest GPU).
pub fn free_vram_gb() -> f64 {
    gpu_info().gpus.iter().map(|g| g.free_gb).fold(0.0, f64::max)
}

/// Encode raw RGB frames to MP4 via ffmpeg subprocess.
pub fn encode_frames_to_mp4(
    frames: &[Vec<u8>],
    width: u32,
    height: u32,
    fps: u32,
    output_path: &str,
) -> Result<String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    if frames.is_empty() {
        anyhow::bail!("No frames to encode");
    }

    let mut child = Command::new("ffmpeg")
        .args([
            "-y", "-f", "rawvideo", "-vcodec", "rawvideo",
            "-s", &format!("{}x{}", width, height),
            "-pix_fmt", "rgb24", "-r", &fps.to_string(),
            "-i", "-",
            "-c:v", "libx264", "-preset", "medium", "-crf", "23",
            "-pix_fmt", "yuv420p",
            output_path,
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        for frame in frames {
            stdin.write_all(frame)?;
        }
    }
    child.wait()?;
    Ok(output_path.to_string())
}

/// Write a WAV file from raw audio samples.
pub fn save_wav(
    samples: &[f32],
    sample_rate: u32,
    output_path: &str,
) -> Result<()> {
    use std::io::Write;
    let path = std::path::Path::new(output_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let num_samples = samples.len() as u32;
    let data_size = num_samples * 2; // 16-bit
    let file_size = 44 + data_size;

    let mut file = std::fs::File::create(output_path)?;

    // Normalize
    let peak = samples.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
    let scale = if peak > 0.0 { 32767.0 / peak.max(1.0) } else { 32767.0 };

    // RIFF header
    file.write_all(b"RIFF")?;
    file.write_all(&(file_size - 8).to_le_bytes())?;
    file.write_all(b"WAVE")?;
    // fmt chunk
    file.write_all(b"fmt ")?;
    file.write_all(&16u32.to_le_bytes())?; // chunk size
    file.write_all(&1u16.to_le_bytes())?;  // PCM
    file.write_all(&1u16.to_le_bytes())?;  // mono
    file.write_all(&sample_rate.to_le_bytes())?;
    file.write_all(&(sample_rate * 2).to_le_bytes())?; // byte rate
    file.write_all(&2u16.to_le_bytes())?;  // block align
    file.write_all(&16u16.to_le_bytes())?; // bits per sample
    // data chunk
    file.write_all(b"data")?;
    file.write_all(&data_size.to_le_bytes())?;

    for &s in samples {
        let clamped = (s * scale).clamp(-32768.0, 32767.0) as i16;
        file.write_all(&clamped.to_le_bytes())?;
    }

    Ok(())
}
