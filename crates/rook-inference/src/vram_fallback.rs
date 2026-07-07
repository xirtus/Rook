//! VRAM-aware model dispatch chain.
//!
//! When a video/audio generation request arrives, this module selects the best
//! backend based on available GPU memory and the requested parameters.
//!
//! ## Fallback chain (video)
//! 1. CogVideoX 6B  → requires ≥ 16 GB VRAM, FP16
//! 2. CogVideoX 2B  → requires ≥ 8 GB VRAM, FP16
//! 3. Wan 2.2 T2V   → requires ≥ 6 GB VRAM, FP16
//! 4. Pyramid Flow  → requires ≥ 4 GB VRAM, FP16 (efficient)
//! 5. Ken Burns     → CPU only, always available
//!
//! ## Fallback chain (audio)
//! 1. MusicGen large  → requires ≥ 8 GB VRAM
//! 2. MusicGen medium → requires ≥ 4 GB VRAM
//! 3. MusicGen small  → requires ≥ 2 GB VRAM
//! 4. Procedural synth → CPU only, always available

use crate::gpu_info;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelVariant {
    pub name: String,
    pub hf_id: String,
    pub min_vram_gb: f64,
    pub recommended_vram_gb: f64,
    pub cpu_fallback: bool,
    pub precision: ModelPrecision,
    pub generation_type: GenerationType,
    pub max_duration_s: f64,
    pub max_resolution: Option<(u32, u32)>,
    pub supports_lora: bool,
    pub supports_i2v: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelPrecision { FP32, FP16, BF16, INT8, INT4 }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GenerationType { TextToVideo, ImageToVideo, TextToAudio, TextToImage, KenBurns }

pub fn video_models() -> Vec<ModelVariant> {
    vec![
        ModelVariant {
            name: "CogVideoX-6B".into(), hf_id: "THUDM/CogVideoX-6b".into(),
            min_vram_gb: 14.0, recommended_vram_gb: 16.0, cpu_fallback: false,
            precision: ModelPrecision::FP16, generation_type: GenerationType::TextToVideo,
            max_duration_s: 6.0, max_resolution: Some((720, 480)),
            supports_lora: true, supports_i2v: true,
        },
        ModelVariant {
            name: "CogVideoX-2B".into(), hf_id: "THUDM/CogVideoX-2b".into(),
            min_vram_gb: 7.0, recommended_vram_gb: 8.0, cpu_fallback: false,
            precision: ModelPrecision::FP16, generation_type: GenerationType::TextToVideo,
            max_duration_s: 6.0, max_resolution: Some((720, 480)),
            supports_lora: true, supports_i2v: true,
        },
        ModelVariant {
            name: "WanVideo-2.2".into(), hf_id: "Wan-AI/Wan2.2-T2V-14B".into(),
            min_vram_gb: 5.0, recommended_vram_gb: 8.0, cpu_fallback: false,
            precision: ModelPrecision::FP16, generation_type: GenerationType::TextToVideo,
            max_duration_s: 5.0, max_resolution: Some((1280, 720)),
            supports_lora: false, supports_i2v: false,
        },
        ModelVariant {
            name: "PyramidFlow".into(), hf_id: "rain1011/pyramid-flow-sd3".into(),
            min_vram_gb: 3.0, recommended_vram_gb: 4.0, cpu_fallback: false,
            precision: ModelPrecision::FP16, generation_type: GenerationType::TextToVideo,
            max_duration_s: 10.0, max_resolution: Some((768, 768)),
            supports_lora: false, supports_i2v: false,
        },
        ModelVariant {
            name: "KenBurns".into(), hf_id: String::new(),
            min_vram_gb: 0.0, recommended_vram_gb: 0.0, cpu_fallback: true,
            precision: ModelPrecision::FP32, generation_type: GenerationType::KenBurns,
            max_duration_s: 300.0, max_resolution: Some((3840, 2160)),
            supports_lora: false, supports_i2v: false,
        },
    ]
}

pub fn audio_models() -> Vec<ModelVariant> {
    vec![
        ModelVariant {
            name: "MusicGen-Large".into(), hf_id: "facebook/musicgen-large".into(),
            min_vram_gb: 6.0, recommended_vram_gb: 8.0, cpu_fallback: false,
            precision: ModelPrecision::FP16, generation_type: GenerationType::TextToAudio,
            max_duration_s: 30.0, max_resolution: None,
            supports_lora: false, supports_i2v: false,
        },
        ModelVariant {
            name: "MusicGen-Medium".into(), hf_id: "facebook/musicgen-medium".into(),
            min_vram_gb: 3.0, recommended_vram_gb: 4.0, cpu_fallback: false,
            precision: ModelPrecision::FP16, generation_type: GenerationType::TextToAudio,
            max_duration_s: 30.0, max_resolution: None,
            supports_lora: false, supports_i2v: false,
        },
        ModelVariant {
            name: "MusicGen-Small".into(), hf_id: "facebook/musicgen-small".into(),
            min_vram_gb: 1.5, recommended_vram_gb: 2.0, cpu_fallback: false,
            precision: ModelPrecision::FP16, generation_type: GenerationType::TextToAudio,
            max_duration_s: 30.0, max_resolution: None,
            supports_lora: false, supports_i2v: false,
        },
        ModelVariant {
            name: "ProceduralSynth".into(), hf_id: String::new(),
            min_vram_gb: 0.0, recommended_vram_gb: 0.0, cpu_fallback: true,
            precision: ModelPrecision::FP32, generation_type: GenerationType::TextToAudio,
            max_duration_s: 600.0, max_resolution: None,
            supports_lora: false, supports_i2v: false,
        },
    ]
}

#[derive(Debug, Clone)]
pub struct DispatchResult {
    pub model: ModelVariant,
    pub free_vram_gb: f64,
    pub skipped: usize,
    pub reason: String,
    pub cpu_fallback: bool,
}

/// Select the best available model for the given generation request.
pub fn dispatch(
    available_models: &[ModelVariant],
    requested_duration: Option<f64>,
    requested_resolution: Option<(u32, u32)>,
    require_lora: bool,
    require_i2v: bool,
) -> DispatchResult {
    let gpu = gpu_info();
    let free_vram = gpu.gpus.iter().map(|g| g.free_gb).fold(0.0, f64::max);
    let mut skipped = 0usize;
    let mut best_cpu: Option<&ModelVariant> = None;

    for model in available_models {
        if require_lora && !model.supports_lora { skipped += 1; continue; }
        if require_i2v && !model.supports_i2v { skipped += 1; continue; }
        if let Some(dur) = requested_duration {
            if dur > model.max_duration_s { skipped += 1; continue; }
        }
        if let Some((w, h)) = requested_resolution {
            if let Some((mw, mh)) = model.max_resolution {
                if w > mw || h > mh { skipped += 1; continue; }
            }
        }
        if model.cpu_fallback { best_cpu = Some(model); continue; }
        if free_vram >= model.min_vram_gb {
            return DispatchResult {
                model: model.clone(), free_vram_gb: free_vram, skipped,
                reason: format!("Selected {} ({} GB free ≥ {} GB required)",
                    model.name, free_vram, model.min_vram_gb),
                cpu_fallback: false,
            };
        }
        skipped += 1;
    }

    if let Some(cpu_model) = best_cpu {
        let min_required = available_models.iter().filter(|m| !m.cpu_fallback)
            .map(|m| m.min_vram_gb).fold(f64::MAX, f64::min);
        DispatchResult {
            model: cpu_model.clone(), free_vram_gb: free_vram, skipped,
            reason: format!("Falling back to CPU: {} ({} GB free, need ≥ {} GB for GPU)",
                cpu_model.name, free_vram, min_required),
            cpu_fallback: true,
        }
    } else {
        let first = &available_models[0];
        DispatchResult {
            model: first.clone(), free_vram_gb: free_vram,
            skipped: available_models.len().saturating_sub(1),
            reason: format!("No suitable model; using {}", first.name),
            cpu_fallback: true,
        }
    }
}

pub fn dispatch_video(dur: Option<f64>, res: Option<(u32, u32)>, require_i2v: bool) -> DispatchResult {
    dispatch(&video_models(), dur, res, false, require_i2v)
}

pub fn dispatch_audio(dur: Option<f64>) -> DispatchResult {
    dispatch(&audio_models(), dur, None, false, false)
}

pub fn can_run(model: &ModelVariant) -> bool {
    if model.cpu_fallback { return true; }
    crate::free_vram_gb() >= model.min_vram_gb
}

pub fn runnable_models() -> Vec<ModelVariant> {
    let mut result = Vec::new();
    for model in video_models().iter().chain(audio_models().iter()) {
        if can_run(model) { result.push(model.clone()); }
    }
    result
}

pub fn max_batch_size(model: &ModelVariant) -> usize {
    if model.cpu_fallback { return 1; }
    let free = crate::free_vram_gb();
    if free < model.min_vram_gb { 0 } else { (free / model.min_vram_gb) as usize }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_always_returns() {
        let r = dispatch_video(None, None, false);
        assert!(!r.model.name.is_empty());
    }

    #[test]
    fn dispatch_i2v_constraint() {
        let r = dispatch_video(Some(6.0), Some((720, 480)), true);
        assert!(r.model.supports_i2v || r.cpu_fallback);
    }

    #[test]
    fn cpu_fallback_runnable() {
        assert!(can_run(&video_models().last().unwrap()));
    }

    #[test]
    fn model_registry_valid() {
        for m in video_models() {
            assert!(!m.name.is_empty());
            if !m.cpu_fallback { assert!(!m.hf_id.is_empty()); }
        }
        for m in audio_models() {
            assert!(!m.name.is_empty());
            if !m.cpu_fallback { assert!(!m.hf_id.is_empty()); }
        }
    }
}
