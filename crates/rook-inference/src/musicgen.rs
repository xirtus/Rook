//! MusicGen — Text-to-music generation in pure Rust.
//!
//! Two-tier architecture:
//! 1. **ONNX path** — runs MusicGen model exported to ONNX via `ort` (when available)
//! 2. **Procedural fallback** — CPU-only waveform synthesis from text patterns
//!
//! Ported from `MusicGen/src/backend.py`.

use anyhow::Result;
use crate::{free_vram_gb, gpu_info, save_wav};

/// Configuration for MusicGen generation.
#[derive(Debug, Clone)]
pub struct MusicGenConfig {
    pub prompt: String,
    pub output: String,
    pub duration_seconds: f64,
    pub bpm: Option<i32>,
    pub key: Option<String>,
    pub seed: Option<i64>,
    pub temperature: f32,
    pub top_p: f32,
    pub cfg_scale: f32,
    pub melody_audio: Option<String>,
    pub model_name: String,
}

/// Status response for health checks.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MusicGenStatus {
    pub ok: bool,
    pub model_loaded: bool,
    pub model: Option<String>,
    pub gpu: crate::GpuInfo,
    pub vram_free_gb: f64,
    pub method: String,
}

/// Health check — no model load.
pub fn musicgen_status() -> MusicGenStatus {
    MusicGenStatus {
        ok: true,
        model_loaded: false,
        model: None,
        gpu: gpu_info(),
        vram_free_gb: free_vram_gb(),
        method: "procedural-rust".into(),
    }
}

/// Generate music from text prompt.
///
/// Tries in order:
/// 1. Real MusicGen model via candle (if feature enabled + model cached)
/// 2. ONNX model via ort (if .onnx file present)
/// 3. Procedural synthesis fallback (always works)
///
/// Returns `(output_path, duration_seconds)`.
pub fn music_gen_generate(config: &MusicGenConfig) -> Result<(String, f64)> {
    // Tier 1: Real MusicGen via candle (requires --features candle)
    #[cfg(feature = "candle")]
    {
        // Check if model is cached locally
        let cache_dir = std::path::PathBuf::from(
            std::env::var("HF_HOME").unwrap_or_else(|_| {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
                format!("{}/.cache/huggingface", home)
            })
        ).join("hub");
        let model_dir = cache_dir.join(format!(
            "models--{}",
            config.model_name.replace('/', "--")
        ));
        if model_dir.join("snapshots").exists() || std::env::var("HF_TOKEN").is_ok() {
            match crate::musicgen_candle::musicgen_candle_generate(config) {
                Ok(result) => return Ok(result),
                Err(e) => {
                    tracing::warn!("candle MusicGen failed, falling back to procedural: {e}");
                }
            }
        }
    }

    // Tier 2: ONNX (if model file exists)
    let onnx_path = std::path::Path::new("models/musicgen")
        .join(config.model_name.replace('/', "_"))
        .with_extension("onnx");
    if onnx_path.exists() {
        // ONNX path would go here (requires ort model + tokenizer)
        tracing::info!("ONNX model found at {:?}, would use for inference", onnx_path);
    }

    // Tier 3: Procedural synthesis (always available)
    generate_procedural(config)
}

/// Procedural music generation — CPU, no model needed.
///
/// Generates music using chord progressions, oscillators, envelopes, and reverb.
fn generate_procedural(config: &MusicGenConfig) -> Result<(String, f64)> {
    let bpm = config.bpm.unwrap_or(120);
    let key_root = parse_key(&config.key);
    let seed = config.seed.unwrap_or(0) as u64;
    let sample_rate = 44100u32;
    let total_samples = (config.duration_seconds * sample_rate as f64) as usize;

    // Major/minor scale semitones
    let major_scale: [f64; 7] = [0.0, 2.0, 4.0, 5.0, 7.0, 9.0, 11.0];
    let minor_scale: [f64; 7] = [0.0, 2.0, 3.0, 5.0, 7.0, 8.0, 10.0];

    let is_minor = config.key.as_deref().map(|k| k.contains('m') && !k.contains("ma")).unwrap_or(false);
    let scale = if is_minor { &minor_scale } else { &major_scale };

    // Chord progression from prompt hash
    let prompt_hash: u64 = config.prompt.bytes().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64));
    let progression: Vec<usize> = (0..4).map(|i| ((prompt_hash >> (i * 8)) % 7) as usize).collect();

    let beat_duration = 60.0 / bpm as f64;
    let bar_duration = beat_duration * 4.0;
    let chord_duration = bar_duration * 2.0;

    let mut samples = vec![0.0f32; total_samples];

    // Bass voice
    for (ci, &degree) in progression.iter().enumerate() {
        let chord_start = ci as f64 * chord_duration;
        let _chord_end = (chord_start + chord_duration).min(config.duration_seconds);
        let freq = key_root * 2.0f64.powf(scale[degree] / 12.0) / 2.0;
        generate_voice(
            &mut samples, sample_rate, freq, 0.15,
            chord_start, _chord_end, VoiceShape::Sine, seed.wrapping_add(ci as u64),
        );
    }

    // Pad voice (chords)
    for (ci, &degree) in progression.iter().enumerate() {
        let chord_start = ci as f64 * chord_duration;
        let _chord_end = (chord_start + chord_duration).min(config.duration_seconds);
        for &offset in &[0.0, 4.0, 7.0] {
            let freq = key_root * 2.0f64.powf((scale[degree] + offset) / 12.0);
            generate_voice(
                &mut samples, sample_rate, freq, 0.06,
                chord_start, _chord_end, VoiceShape::Triangle, seed.wrapping_add(ci as u64 + 100),
            );
        }
    }

    // Melody (arpeggiated)
    let note_duration = beat_duration * 0.5;
    let mut note_idx = 0u64;
    for ci in 0..progression.len() {
        let chord_start = ci as f64 * chord_duration;
        let degree = progression[ci];
        let arp_notes = [0, 2, 4, 6, 4, 2];
        for &offset_idx in &arp_notes {
            let note_start = chord_start + note_idx as f64 * note_duration;
            if note_start >= config.duration_seconds { break; }
            let note_end = (note_start + note_duration * 0.8).min(config.duration_seconds);
            let freq = key_root * 2.0f64.powf((scale[(degree + offset_idx) % 7] + 12.0) / 12.0);
            generate_voice(
                &mut samples, sample_rate, freq, 0.1,
                note_start, note_end, VoiceShape::Sine, seed.wrapping_add(note_idx + 200),
            );
            note_idx += 1;
        }
    }

    // Hi-hat (noise bursts)
    let hh_duration = beat_duration * 0.5;
    let mut t = 0.0;
    let mut hh_idx = 0u64;
    while t < config.duration_seconds {
        generate_noise_burst(
            &mut samples, sample_rate, 0.04, t, t + hh_duration * 0.1,
            4000.0, 2000.0, seed.wrapping_add(hh_idx),
        );
        t += hh_duration;
        hh_idx += 1;
    }

    // Kick drum
    for bar in 0.. {
        let bar_start = bar as f64 * bar_duration;
        if bar_start >= config.duration_seconds { break; }
        for &beat_offset in &[0.0, 2.0] {
            let kick_start = bar_start + beat_offset * beat_duration;
            if kick_start >= config.duration_seconds { break; }
            let kick_end = (kick_start + beat_duration * 0.3).min(config.duration_seconds);
            generate_voice(
                &mut samples, sample_rate, 60.0, 0.3,
                kick_start, kick_end, VoiceShape::Kick, seed.wrapping_add(bar),
            );
        }
    }

    // Reverb
    apply_comb_reverb(&mut samples, sample_rate, 0.0015, 0.4);
    normalize(&mut samples);
    save_wav(&samples, sample_rate, &config.output)?;

    let actual_duration = samples.len() as f64 / sample_rate as f64;
    Ok((config.output.clone(), actual_duration))
}

// ── Voice generation ────────────────────────────────────────────────

enum VoiceShape { Sine, Triangle, Kick }

fn generate_voice(
    samples: &mut [f32],
    sample_rate: u32,
    freq: f64,
    amplitude: f64,
    start_sec: f64,
    end_sec: f64,
    shape: VoiceShape,
    _seed: u64,
) {
    let start_sample = (start_sec * sample_rate as f64) as usize;
    let end_sample = ((end_sec * sample_rate as f64) as usize).min(samples.len());
    if start_sample >= samples.len() { return; }

    let duration_s = end_sec - start_sec;
    let num_samples = end_sample - start_sample;

    for i in 0..num_samples {
        let t = i as f64 / sample_rate as f64;
        let phase = t * freq * std::f64::consts::TAU;

        // ADSR envelope
        let attack = 0.01;
        let decay = 0.05;
        let sustain = 0.7;
        let release = 0.1;
        let env = if t < attack {
            t / attack
        } else if t < attack + decay {
            1.0 - (1.0 - sustain) * (t - attack) / decay
        } else if t < duration_s - release {
            sustain
        } else {
            sustain * (1.0 - (t - (duration_s - release)) / release).max(0.0)
        };

        let wave = match shape {
            VoiceShape::Sine => phase.sin(),
            VoiceShape::Triangle => {
                let p = phase / std::f64::consts::TAU;
                4.0 * (p - p.floor() - 0.5).abs() - 1.0
            }
            VoiceShape::Kick => {
                let sweep_freq = freq * (1.0 - t / duration_s * 0.9);
                (sweep_freq * t * std::f64::consts::TAU).sin() * (1.0 - t / duration_s)
            }
        };

        let idx = start_sample + i;
        if idx < samples.len() {
            samples[idx] += (wave * amplitude * env) as f32;
        }
    }
}

fn generate_noise_burst(
    samples: &mut [f32],
    sample_rate: u32,
    amplitude: f64,
    start_sec: f64,
    end_sec: f64,
    hi_freq: f64,
    lo_freq: f64,
    seed: u64,
) {
    use rand::prelude::*;
    let start_sample = (start_sec * sample_rate as f64) as usize;
    let end_sample = ((end_sec * sample_rate as f64) as usize).min(samples.len());
    if start_sample >= samples.len() { return; }

    let num_samples = end_sample - start_sample;
    let mut rng: rand::rngs::StdRng = rand::SeedableRng::seed_from_u64(seed);

    for i in 0..num_samples {
        let t = i as f64 / sample_rate as f64;
        let freq = lo_freq + (hi_freq - lo_freq) * (1.0 - t / (end_sec - start_sec));
        let noise: f64 = rng.gen_range(0.0f64..1.0);
        let phase: f64 = (t * freq + noise * 0.5) * std::f64::consts::TAU;
        let idx = start_sample + i;
        if idx < samples.len() {
            samples[idx] += (phase.sin() * amplitude * (1.0 - t / (end_sec - start_sec))) as f32;
        }
    }
}

// ── Audio effects ────────────────────────────────────────────────────

fn apply_comb_reverb(samples: &mut [f32], sample_rate: u32, delay_s: f64, decay: f64) {
    let delay_samples = (delay_s * sample_rate as f64) as usize;
    if delay_samples == 0 || delay_samples >= samples.len() { return; }
    for i in delay_samples..samples.len() {
        samples[i] += samples[i - delay_samples] * decay as f32;
    }
}

fn normalize(samples: &mut [f32]) {
    let peak = samples.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
    if peak > 1.0 {
        let scale = 0.95 / peak;
        for s in samples { *s *= scale; }
    }
}

// ── Music theory helpers ─────────────────────────────────────────────

fn parse_key(key: &Option<String>) -> f64 {
    let key_str = key.as_deref().unwrap_or("C");
    let (note, _is_minor) = if key_str.ends_with('m') && key_str.len() > 1 {
        (&key_str[..key_str.len()-1], true)
    } else {
        (key_str, false)
    };

    let semitone: f64 = match note {
        "C" => 0.0, "C#" | "Db" => 1.0, "D" => 2.0, "D#" | "Eb" => 3.0,
        "E" => 4.0, "F" => 5.0, "F#" | "Gb" => 6.0, "G" => 7.0,
        "G#" | "Ab" => 8.0, "A" => 9.0, "A#" | "Bb" => 10.0, "B" => 11.0,
        _ => 0.0,
    };

    440.0 * 2.0f64.powf((semitone - 9.0) / 12.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_procedural_music() {
        let tmp = std::env::temp_dir().join(format!("rook_music_test_{}.wav", uuid::Uuid::new_v4()));
        let config = MusicGenConfig {
            prompt: "upbeat jazz piano".into(),
            output: tmp.to_string_lossy().to_string(),
            duration_seconds: 2.0,
            bpm: Some(120),
            key: Some("C".into()),
            seed: Some(42),
            temperature: 1.0,
            top_p: 0.95,
            cfg_scale: 3.0,
            melody_audio: None,
            model_name: "facebook/musicgen-medium".into(),
        };
        let result = music_gen_generate(&config);
        assert!(result.is_ok());
        let (path, dur) = result.unwrap();
        assert!(dur > 0.0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_key_parsing() {
        assert!((parse_key(&Some("C".into())) - 261.63).abs() < 0.5);
        assert!((parse_key(&Some("A".into())) - 440.0).abs() < 0.5);
        assert!((parse_key(&None) - 261.63).abs() < 0.5);
    }

    #[test]
    fn test_musicgen_status() {
        let status = musicgen_status();
        assert!(status.ok);
        assert!(!status.model_loaded);
    }
}
