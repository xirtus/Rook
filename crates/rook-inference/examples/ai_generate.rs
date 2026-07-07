//! Example: AI generation pipeline demo.
//!
//! Exercises all Rust-native generation paths:
//! - MusicGen (procedural synthesis)
//! - Ken Burns (procedural video)
//! - Pyramid Flow (diffusion pipeline)
//! - VRAM-aware model dispatch
//!
//! Usage:
//!   cargo run --example ai_generate
//!   cargo run --example ai_generate -- --music "upbeat jazz" --duration 10
//!   cargo run --example ai_generate -- --video "sunset over mountains" --pyramid

use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let music_prompt = get_arg(&args, "--music").unwrap_or("upbeat electronic synthwave");
    let video_prompt = get_arg(&args, "--video").unwrap_or("a serene mountain lake at sunset");
    let duration = get_arg(&args, "--duration")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(5.0);
    let output_dir = PathBuf::from(
        get_arg(&args, "--output-dir").unwrap_or("/tmp/rook_ai_demo"),
    );
    let use_pyramid = args.contains(&"--pyramid".to_string());
    let use_wan = args.contains(&"--wan".to_string());
    let use_cog = args.contains(&"--cog".to_string());

    std::fs::create_dir_all(&output_dir)?;
    println!("=== Rook AI Generation Demo ===");
    println!("Output directory: {}", output_dir.display());
    println!();

    // ── 1. GPU diagnostic ──────────────────────────────────────────────
    let gpu = rook_inference::gpu_info();
    println!("GPU Info:");
    println!("  CUDA available: {}", gpu.cuda);
    for g in &gpu.gpus {
        println!(
            "  GPU {}: {} ({:.1} GB total, {:.1} GB free)",
            g.index, g.name, g.total_gb, g.free_gb
        );
    }
    if !gpu.cuda {
        println!("  Note: Running on CPU. Diffusion pipelines use procedural fallbacks.");
    }
    println!();

    // ── 2. MusicGen ────────────────────────────────────────────────────
    println!("--- MusicGen: Procedural Synthesis ---");
    {
        let output = output_dir.join("music_gen_output.wav");
        let config = rook_inference::musicgen::MusicGenConfig {
            prompt: music_prompt.to_string(),
            output: output.to_string_lossy().to_string(),
            duration_seconds: duration,
            bpm: Some(120),
            key: Some("Am".to_string()),
            seed: Some(42),
            temperature: 1.0,
            top_p: 0.95,
            cfg_scale: 3.0,
            melody_audio: None,
            model_name: "facebook/musicgen-medium".to_string(),
        };

        match rook_inference::musicgen::music_gen_generate(&config) {
            Ok((path, dur)) => {
                println!("  ✅ Generated {}", path);
                println!("     Duration: {:.1}s", dur);
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                println!("     Size: {} bytes", size);
            }
            Err(e) => println!("  ❌ MusicGen failed: {e}"),
        }
    }
    println!();

    // ── 3. Ken Burns video ──────────────────────────────────────────────
    println!("--- Ken Burns: Procedural Video ---");
    {
        let output = output_dir.join("kenburns_output.mp4");
        let config = rook_inference::kenburns::KenBurnsConfig {
            prompt: video_prompt.to_string(),
            output: output.to_string_lossy().to_string(),
            duration_seconds: duration,
            resolution: "1280x720".to_string(),
            fps: 24,
            seed: Some(43),
        };

        match rook_inference::kenburns::ken_burns_video(&config) {
            Ok((path, dur)) => {
                println!("  ✅ Generated {}", path);
                println!("     Duration: {:.1}s", dur);
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                println!("     Size: {} bytes ({:.1} MB)", size, size as f64 / 1e6);
            }
            Err(e) => println!("  ❌ Ken Burns failed: {e}"),
        }
    }
    println!();

    // ── 4. VRAM dispatch info ───────────────────────────────────────────
    println!("--- VRAM-Aware Model Dispatch ---");
    let video_dispatch = rook_inference::vram_fallback::dispatch_video(
        Some(duration), Some((1280, 720)), false,
    );
    println!("  Selected model: {}", video_dispatch.model.name);
    println!("  Free VRAM: {:.1} GB", video_dispatch.free_vram_gb);
    println!("  Reason: {}", video_dispatch.reason);
    println!("  CPU fallback: {}", video_dispatch.cpu_fallback);

    let audio_dispatch = rook_inference::vram_fallback::dispatch_audio(Some(duration));
    println!("  Audio model: {}", audio_dispatch.model.name);

    let runnable = rook_inference::vram_fallback::runnable_models();
    println!("  Runnable models: {}", runnable.len());
    for m in &runnable {
        println!("    - {} ({:.1} GB min)", m.name, m.min_vram_gb);
    }
    println!();

    // ── 5. Pyramid Flow ─────────────────────────────────────────────────
    if use_pyramid || (!use_wan && !use_cog) {
        println!("--- Pyramid Flow: Diffusion Pipeline ---");
        let output = output_dir.join("pyramid_output.mp4");
        let config = rook_inference::pyramid_flow::PyramidFlowConfig {
            prompt: video_prompt.to_string(),
            negative_prompt: None,
            width: 512,
            height: 512,
            num_frames: 49,
            fps: 24,
            seed: Some(44),
            cfg_scale: 7.0,
            output: output.clone(),
            model_dir: None,
            cpu: true,
            num_stages: 2,
            temporal_compression: 4,
        };

        match rook_inference::pyramid_flow::pyramid_flow_generate(&config) {
            Ok((path, dur)) => {
                println!("  ✅ Generated {}", path);
                println!("     Duration: {:.1}s", dur);
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                println!("     Size: {} bytes ({:.1} MB)", size, size as f64 / 1e6);
            }
            Err(e) => println!("  ❌ Pyramid Flow failed: {e}"),
        }
        println!();
    }

    // ── 6. WanVideo ─────────────────────────────────────────────────────
    if use_wan {
        println!("--- WanVideo 2.2 ---");
        let output = output_dir.join("wan_output.mp4");
        let cfg = rook_inference::wan_video::WanVideoConfig {
            prompt: video_prompt.to_string(),
            width: 1280, height: 720,
            num_frames: 21, fps: 24,
            seed: Some(45),
            cfg_scale: 5.0,
            num_inference_steps: 20,
            output: output.clone(),
            cpu: true,
            ..Default::default()
        };
        match rook_inference::wan_video::wan_video_generate(&cfg) {
            Ok((path, dur)) => println!("  ✅ Generated {} ({:.1}s)", path, dur),
            Err(e) => println!("  ❌ WanVideo failed: {e}"),
        }
        println!();
    }

    // ── 7. CogVideoX ────────────────────────────────────────────────────
    if use_cog {
        println!("--- CogVideoX ---");
        let output = output_dir.join("cog_output.mp4");
        let cfg = rook_inference::cog_video::CogVideoXConfig {
            model: rook_inference::cog_video::CogVideoXModel::V2B,
            prompt: video_prompt.to_string(),
            width: 720, height: 480,
            num_frames: 13, fps: 24,
            seed: Some(46),
            cfg_scale: 6.0,
            num_inference_steps: 20,
            output: output.clone(),
            cpu: true,
            ..Default::default()
        };
        match rook_inference::cog_video::cog_video_generate(&cfg) {
            Ok((path, dur)) => println!("  ✅ Generated {} ({:.1}s)", path, dur),
            Err(e) => println!("  ❌ CogVideoX failed: {e}"),
        }
        println!();
    }

    // ── 8. Flash Attention info ─────────────────────────────────────────
    println!("--- Flash Attention ---");
    println!("  Available: {}", rook_inference::flash_attn::flash_attn_available());
    let (std_b, flash_b, ratio) = rook_inference::flash_attn::memory_savings(1024, 64);
    println!("  Memory seq=1024: std={}B, flash={}B, ratio={:.1}x", std_b, flash_b, ratio);

    // ── 9. LoRA scan ────────────────────────────────────────────────────
    let lora_dir = rook_inference::lora::default_lora_dir();
    match rook_inference::lora::scan_lora_directory(&lora_dir) {
        Ok(adapters) => {
            println!("LoRA: {} adapters in {}", adapters.len(), lora_dir.display());
            for a in &adapters {
                println!("  - {} (rank {})", a.name, a.rank);
            }
        }
        Err(_) => {}
    }

    println!();
    println!("=== Demo complete ===");
    println!("Output files in: {}", output_dir.display());
    Ok(())
}

fn get_arg<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let idx = args.iter().position(|a| a == flag)?;
    args.get(idx + 1).map(|s| s.as_str())
}
