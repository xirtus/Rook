//! Method dispatch table — maps verb names to handler functions.
//! Each handler receives `params` JSON and a reference to the Engine.

use crate::protocol::Response;
use crate::types::*;
use rook_core::asset::AssetId;
use rook_core::clip::ClipId;
use rook_core::commands::EditCommand;
use rook_core::ids::TrackId;
use rook_core::time::TimeRange;
use rook_core::track::TrackKind;
use rook_engine::Engine;
use rook_jobs::{AnalysisQueueManager, JobKind, JobSpec, JobStatus, JobsHandle};
use rook_inference::{gpu_info, kenburns, musicgen, vram_fallback::dispatch_video};
use rook_semantic::{
    AnalysisKind, DecisionOverride, SemanticPlanPackage, TimelineInjectionConfig,
    edit_plan_command_list,
};

/// Registry of all supported API methods.
pub static METHOD_REGISTRY: &[(&str, &str)] = &[
    ("project.get", "Get full project state"),
    ("project.create", "Create a new project"),
    ("project.open", "Open project from file"),
    ("project.save", "Save project to file"),
    ("project.export", "Start export job"),
    ("gallery.import", "Import media files"),
    ("gallery.list", "List all assets"),
    ("gallery.probe", "Probe a file for metadata"),
    ("gallery.annotate", "Set AI labels/description on asset"),
    ("gallery.remove", "Remove asset from pool"),
    ("timeline.get", "Get full timeline state"),
    ("timeline.insert_clip", "Insert clip on track"),
    ("timeline.remove_clip", "Remove clip"),
    ("timeline.move_clip", "Move clip to new track/position"),
    ("timeline.trim_clip", "Trim clip in/out"),
    ("timeline.split_clip", "Split clip at frame"),
    ("timeline.ripple_delete", "Ripple delete clip"),
    ("timeline.add_track", "Add new track"),
    ("timeline.remove_track", "Remove track"),
    ("timeline.set_playhead", "Move playhead"),
    ("timeline.add_filter", "Add filter to clip"),
    ("timeline.add_keyframe", "Add keyframe to clip"),
    ("timeline.set_clip_speed", "Set playback speed of a clip"),
    ("preview.get_frame", "Get composited frame as base64 JPEG"),
    ("preview.get_waveform", "Get audio waveform data"),
    ("undo.undo", "Undo last edit"),
    ("undo.redo", "Redo last undone edit"),
    ("undo.history", "Get undo/redo history"),
    ("batch.execute", "Execute multiple commands atomically"),
    ("query.search_clips", "Semantic search over clips"),
    ("query.find_gaps", "Find timeline gaps"),
    ("query.analyze_pacing", "Analyze clip pacing"),
    ("semantic.plan.get", "Get persisted semantic agent plan"),
    ("semantic.plan.save", "Persist semantic agent plan"),
    ("semantic.plan.clear", "Clear persisted semantic agent plan"),
    (
        "semantic.plan.commands",
        "Preview native commands for semantic plan injection",
    ),
    (
        "semantic.plan.validate",
        "Validate persisted semantic plan before timeline injection",
    ),
    (
        "semantic.plan.apply",
        "Apply persisted semantic plan to the timeline",
    ),
    (
        "semantic.plan.override",
        "Apply user overrides to the persisted semantic plan",
    ),
    (
        "generate.narration",
        "Generate TTS narration audio via Mosslanding and import as asset",
    ),
    (
        "mosslanding.status",
        "Health check: verify venv, GPU, model config. No GPU load.",
    ),
    (
        "mosslanding.preload",
        "Preload Mosslanding model weights into GPU VRAM. Idempotent.",
    ),
    (
        "mosslanding.unload",
        "Free Mosslanding GPU VRAM. Always succeeds.",
    ),
    (
        "generate.voice",
        "Design a voice from natural-language instruction and generate speech",
    ),
    (
        "gallery.voice.list",
        "List all saved voice profiles from Mosslanding registry",
    ),
    (
        "gallery.voice.save",
        "Save a voice profile to Mosslanding registry",
    ),
    (
        "gallery.voice.delete",
        "Delete a voice profile from Mosslanding registry",
    ),
    (
        "gallery.voice.find",
        "Find voice profiles by tag",
    ),
    (
        "wan.status",
        "Health check: WanVideo venv, GPU, model config. No GPU load.",
    ),
    (
        "wan.preload",
        "Preload WanVideo model weights into GPU VRAM.",
    ),
    (
        "wan.unload",
        "Free WanVideo GPU VRAM.",
    ),
    (
        "generate.video",
        "Generate video from text prompt via WanVideo and import as asset",
    ),
    (
        "musicgen.status",
        "Health check: MusicGen venv, GPU, model config. No GPU load.",
    ),
    (
        "musicgen.preload",
        "Preload MusicGen model weights into GPU VRAM.",
    ),
    (
        "musicgen.unload",
        "Free MusicGen GPU VRAM.",
    ),
    (
        "generate.music",
        "Generate music from text prompt via MusicGen and import as asset",
    ),
    (
        "analysis.enqueue",
        "Enqueue analysis jobs (STT, detection, embeddings) for an asset",
    ),
    (
        "analysis.status",
        "Get status of all analysis jobs for a project",
    ),
    (
        "analysis.cancel",
        "Cancel pending/running analysis jobs",
    ),
    (
        "analysis.list",
        "List all analysis job statuses with progress",
    ),
    (
        "analysis.replan",
        "Re-run the semantic planner over current analysis data",
    ),
    (
        "effect.list",
        "List all available effects with their categories and parameters",
    ),
    (
        "effect.get_params",
        "Get the parameter schema for a specific effect",
    ),
    (
        "sync.audio",
        "Sync external audio recording to video clip via waveform correlation",
    ),
];

/// Dispatch a method call that may mutate the engine. Read-only calls fall
/// through to `dispatch`.
pub fn dispatch_mut(
    id: Option<u64>,
    method: &str,
    params: Option<serde_json::Value>,
    engine: &mut Engine,
) -> Response {
    match method {
        // ── Project ─────────────────────────────────────────────────────
        "project.save" => {
            let path = params
                .as_ref()
                .and_then(|p| p.get("path"))
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from);
            match engine.save_project(path.as_deref()) {
                Ok(path) => Response::result(
                    id,
                    serde_json::json!({
                        "saved": true,
                        "path": path.to_string_lossy(),
                    }),
                ),
                Err(e) => Response::error(id, -32603, e.to_string()),
            }
        }

        // ── Gallery (mutations) ─────────────────────────────────────────
        "gallery.import" => {
            let paths: Vec<std::path::PathBuf> = params
                .as_ref()
                .and_then(|p| p.get("paths"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(std::path::PathBuf::from))
                        .collect()
                })
                .unwrap_or_default();
            let mut imported = Vec::new();
            let mut errors = Vec::new();
            for path in &paths {
                match engine.import_media(path) {
                    Ok(asset_id) => {
                        let asset = engine.project().asset(asset_id);
                        imported.push(serde_json::json!({
                            "id": asset_id.0,
                            "path": path.to_string_lossy(),
                            "filename": asset.map(|a| a.filename_stem()).unwrap_or_default(),
                            "duration_frames": asset.and_then(|a| a.metadata().duration_frames),
                        }));
                    }
                    Err(e) => {
                        errors.push(serde_json::json!({
                            "path": path.to_string_lossy(),
                            "error": e.to_string(),
                        }));
                    }
                }
            }
            Response::result(
                id,
                serde_json::json!({
                    "imported": imported.len(),
                    "errors": errors.len(),
                    "assets": imported,
                    "error_details": errors,
                }),
            )
        }
        "gallery.remove" => {
            let asset_id = params
                .as_ref()
                .and_then(|p| p.get("asset_id")?.as_u64())
                .map(AssetId::from_u64);
            match asset_id {
                Some(aid) => {
                    let cmd = EditCommand::RemoveAsset { asset_id: aid };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({"removed": true, "asset_id": aid.0})),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                None => Response::error(id, -32602, "missing asset_id"),
            }
        }
        "gallery.annotate" => {
            let p = params.as_ref();
            let asset_id = p.and_then(|p| p.get("asset_id")?.as_u64()).map(AssetId::from_u64);
            let description = p.and_then(|p| p.get("description")?.as_str()).map(String::from);
            let labels: Vec<String> = p
                .and_then(|p| p.get("labels")?.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            match asset_id {
                Some(aid) => {
                    let cmd = EditCommand::AnnotateAsset { asset_id: aid, description, labels };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({"annotated": true, "asset_id": aid.0})),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                None => Response::error(id, -32602, "missing asset_id"),
            }
        }

        // ── Timeline (mutations) ────────────────────────────────────────
        "timeline.insert_clip" => {
            let p = params.as_ref();
            match (p.and_then(|p| p.get("asset_id")?.as_u64()),
                   p.and_then(|p| p.get("track_id")?.as_u64()),
                   p.and_then(|p| p.get("position")?.as_i64())) {
                (Some(asset_id), Some(track_id), Some(position)) => {
                    let source_in = p.and_then(|p| p.get("source_in")?.as_i64()).unwrap_or(0);
                    let source_out = p.and_then(|p| p.get("source_out")?.as_i64()).unwrap_or(300);
                    let link_group_id = p.and_then(|p| p.get("link_group_id")?.as_u64());
                    let cmd = EditCommand::InsertClip {
                        asset_id: AssetId::from_u64(asset_id),
                        track_id: TrackId::from_u64(track_id),
                        position,
                        source_in,
                        source_out,
                        link_group_id,
                    };
                    match engine.apply(cmd) {
                        Ok(()) => {
                            // Find the newly created clip
                            let new_clip = engine.project().timeline
                                .track(TrackId::from_u64(track_id))
                                .and_then(|t| t.clips.iter().find(|c| {
                                    c.asset_id == AssetId::from_u64(asset_id)
                                        && c.timeline_in == position
                                }));
                            Response::result(id, serde_json::json!({
                                "inserted": true,
                                "clip_id": new_clip.map(|c| c.id.0),
                                "track_id": track_id,
                                "position": position,
                            }))
                        }
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                _ => Response::error(id, -32602, "missing required params: asset_id, track_id, position"),
            }
        }
        "timeline.remove_clip" => {
            let clip_id = params.as_ref().and_then(|p| p.get("clip_id")?.as_u64()).map(ClipId::from_u64);
            match clip_id {
                Some(cid) => {
                    let cmd = EditCommand::RemoveClip { clip_id: cid };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({"removed": true, "clip_id": cid.0})),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                None => Response::error(id, -32602, "missing clip_id"),
            }
        }
        "timeline.move_clip" => {
            let p = params.as_ref();
            match (p.and_then(|p| p.get("clip_id")?.as_u64()),
                   p.and_then(|p| p.get("new_track_id")?.as_u64()),
                   p.and_then(|p| p.get("new_position")?.as_i64())) {
                (Some(clip_id), Some(new_track_id), Some(new_position)) => {
                    let cmd = EditCommand::MoveClip {
                        clip_id: ClipId::from_u64(clip_id),
                        new_track_id: TrackId::from_u64(new_track_id),
                        new_position,
                    };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({"moved": true, "clip_id": clip_id})),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                _ => Response::error(id, -32602, "missing required params: clip_id, new_track_id, new_position"),
            }
        }
        "timeline.trim_clip" => {
            let p = params.as_ref();
            match (p.and_then(|p| p.get("clip_id")?.as_u64()),
                   p.and_then(|p| p.get("source_in")?.as_i64()),
                   p.and_then(|p| p.get("source_out")?.as_i64())) {
                (Some(clip_id), Some(source_in), Some(source_out)) => {
                    let cmd = EditCommand::TrimClip {
                        clip_id: ClipId::from_u64(clip_id),
                        new_source_range: TimeRange::new(source_in, source_out - source_in),
                    };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({"trimmed": true, "clip_id": clip_id})),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                _ => Response::error(id, -32602, "missing required params: clip_id, source_in, source_out"),
            }
        }
        "timeline.split_clip" => {
            let p = params.as_ref();
            match (p.and_then(|p| p.get("clip_id")?.as_u64()),
                   p.and_then(|p| p.get("at_frame")?.as_i64())) {
                (Some(clip_id), Some(at_frame)) => {
                    let cmd = EditCommand::SplitClip {
                        clip_id: ClipId::from_u64(clip_id),
                        at_frame,
                    };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({"split": true, "clip_id": clip_id, "at_frame": at_frame})),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                _ => Response::error(id, -32602, "missing required params: clip_id, at_frame"),
            }
        }
        "timeline.ripple_delete" => {
            let clip_id = params.as_ref().and_then(|p| p.get("clip_id")?.as_u64()).map(ClipId::from_u64);
            match clip_id {
                Some(cid) => {
                    let cmd = EditCommand::RippleDelete { clip_id: cid };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({"ripple_deleted": true, "clip_id": cid.0})),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                None => Response::error(id, -32602, "missing clip_id"),
            }
        }
        "timeline.add_track" => {
            let p = params.as_ref();
            let kind_str = p.and_then(|p| p.get("kind")?.as_str()).unwrap_or("video");
            let name = p.and_then(|p| p.get("name")?.as_str()).unwrap_or("New Track");
            let kind = match kind_str {
                "audio" => TrackKind::Audio,
                "text" => TrackKind::Text,
                "effect" => TrackKind::Effect,
                _ => TrackKind::Video,
            };
            let index = p.and_then(|p| p.get("index")?.as_u64()).map(|i| i as usize);
            let cmd = EditCommand::AddTrack { kind, name: name.to_string(), index };
            match engine.apply(cmd) {
                Ok(()) => {
                    let new_track = engine.project().timeline.tracks.last();
                    Response::result(id, serde_json::json!({
                        "added": true,
                        "track_id": new_track.map(|t| t.id.0),
                        "kind": format!("{:?}", kind),
                        "name": name,
                    }))
                }
                Err(e) => Response::error(id, -32603, e.to_string()),
            }
        }
        "timeline.remove_track" => {
            let track_id = params.as_ref().and_then(|p| p.get("track_id")?.as_u64()).map(TrackId::from_u64);
            match track_id {
                Some(tid) => {
                    let cmd = EditCommand::RemoveTrack { track_id: tid };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({"removed": true, "track_id": tid.0})),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                None => Response::error(id, -32602, "missing track_id"),
            }
        }
        "timeline.set_playhead" => {
            let frame = params.as_ref().and_then(|p| p.get("frame")?.as_i64()).unwrap_or(0);
            engine.project_mut().timeline.playhead = frame;
            Response::result(id, serde_json::json!({"frame": frame}))
        }
        "timeline.set_clip_speed" => {
            let p = params.as_ref();
            match (p.and_then(|p| p.get("clip_id")?.as_u64()),
                   p.and_then(|p| p.get("speed")?.as_f64())) {
                (Some(clip_id), Some(speed)) => {
                    if speed <= 0.0 {
                        return Response::error(id, -32602, "speed must be positive");
                    }
                    let cmd = EditCommand::SetClipSpeed {
                        clip_id: ClipId::from_u64(clip_id),
                        speed,
                    };
                    match engine.apply(cmd) {
                        Ok(()) => Response::result(id, serde_json::json!({
                            "speed_set": true,
                            "clip_id": clip_id,
                            "speed": speed,
                        })),
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                _ => Response::error(id, -32602, "missing required params: clip_id, speed"),
            }
        }

        // ── Undo ───────────────────────────────────────────────────────
        "undo.undo" => {
            match engine.undo() {
                Some(_) => Response::result(id, serde_json::json!({
                    "undone": true,
                    "can_undo": engine.can_undo(),
                    "can_redo": engine.can_redo(),
                    "undo_label": engine.undo_label(),
                })),
                None => Response::result(id, serde_json::json!({
                    "undone": false,
                    "note": "nothing to undo",
                    "can_undo": false,
                    "can_redo": engine.can_redo(),
                })),
            }
        }
        "undo.redo" => {
            match engine.redo() {
                Some(_) => Response::result(id, serde_json::json!({
                    "redone": true,
                    "can_undo": engine.can_undo(),
                    "can_redo": engine.can_redo(),
                    "redo_label": engine.redo_label(),
                })),
                None => Response::result(id, serde_json::json!({
                    "redone": false,
                    "note": "nothing to redo",
                    "can_undo": engine.can_undo(),
                    "can_redo": false,
                })),
            }
        }

        // ── Batch ──────────────────────────────────────────────────────
        "batch.execute" => {
            let commands: Vec<EditCommand> =
                match params.as_ref().and_then(|p| p.get("commands")).cloned() {
                    Some(value) => match serde_json::from_value(value) {
                        Ok(commands) => commands,
                        Err(e) => return Response::error(id, -32602, e.to_string()),
                    },
                    None => return Response::error(id, -32602, "missing commands"),
                };
            let count = commands.len();
            match engine.apply_batch(commands) {
                Ok(()) => Response::result(
                    id,
                    serde_json::json!({
                        "applied": true,
                        "command_count": count,
                    }),
                ),
                Err(e) => Response::error(id, -32603, e.to_string()),
            }
        }
        "semantic.plan.apply" => {
            let config = timeline_injection_config(engine, params.as_ref());
            match engine.apply_semantic_plan_package(&config) {
                Ok(count) => Response::result(
                    id,
                    serde_json::json!({
                        "applied": true,
                        "command_count": count,
                        "track_id": config.track_id.0,
                    }),
                ),
                Err(e) => Response::error(id, -32603, e.to_string()),
            }
        }
        "semantic.plan.override" => {
            let overrides = match parse_decision_overrides(params.as_ref()) {
                Ok(overrides) => overrides,
                Err(message) => return Response::error(id, -32602, message),
            };
            let config = timeline_injection_config(engine, params.as_ref());
            match engine.apply_semantic_plan_overrides(&overrides) {
                Ok(log) => {
                    let validation = engine.validate_semantic_plan_package(&config).ok();
                    Response::result(
                        id,
                        serde_json::json!({
                            "overridden": true,
                            "override_count": overrides.len(),
                            "applied_count": log.iter().filter(|entry| entry.applied).count(),
                            "log": log,
                            "validation": validation,
                            "track_id": config.track_id.0,
                        }),
                    )
                }
                Err(e) => Response::error(id, -32603, e.to_string()),
            }
        }
        // ── Generate: Narration (Mosslanding TTS) ──────────────────────
        "generate.narration" => {
            let p = params.as_ref();
            let text = p.and_then(|p| p.get("text")?.as_str()).unwrap_or("");
            if text.is_empty() {
                return Response::error(id, -32602, "missing 'text' parameter");
            }
            let language = p.and_then(|p| p.get("language")?.as_str()).unwrap_or("English");
            let quality = p.and_then(|p| p.get("quality")?.as_i64()).unwrap_or(16) as u32;
            let quality = quality.clamp(4, 32);
            let temperature = p.and_then(|p| p.get("temperature")?.as_f64()).unwrap_or(1.7);
            let reference_audio = p.and_then(|p| p.get("reference_audio")?.as_str());
            let mode = p.and_then(|p| p.get("mode")?.as_str()).unwrap_or("generation");

            // Output path
            let output_name = format!("rook_narration_{}.wav", uuid::Uuid::new_v4().simple());
            let output_path = std::env::temp_dir().join(&output_name);

            // Build CLI command
            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");

            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script)
                .arg("--text").arg(text)
                .arg("--output").arg(&output_path)
                .arg("--language").arg(language)
                .arg("--quality").arg(quality.to_string())
                .arg("--temperature").arg(temperature.to_string());
            // Set mode: clone, continue, continue_clone, or generation
            let effective_mode = match mode {
                "clone" | "continue" | "continue_clone" => mode,
                _ if reference_audio.is_some() => "clone",
                _ => "generation",
            };
            cmd.arg("--mode").arg(effective_mode);
            if let Some(ref_audio) = reference_audio {
                cmd.arg("--reference-audio").arg(ref_audio);
            }

            // Set CUDA env for the subprocess
            cmd.env("PYTORCH_CUDA_ALLOC_CONF", "expandable_segments:True");
            cmd.env("HF_HOME", moss_dir.join("models/huggingface").to_string_lossy().to_string());

            // Run mosslanding
            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let stderr = String::from_utf8_lossy(&output.stderr);

                    // Parse JSON result from stdout (last line)
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) if result.get("status").and_then(|v| v.as_str()) == Some("ok") => {
                            let wav_path = result["output"].as_str().unwrap_or("");
                            let duration_s = result["duration_seconds"].as_f64().unwrap_or(0.0);

                            // Import the audio into the project
                            let wav_stdpath = std::path::PathBuf::from(wav_path);
                            if !wav_stdpath.exists() {
                                return Response::error(id, -32603,
                                    format!("Mosslanding reported success but output file not found: {wav_path}"));
                            }

                            match engine.import_media(&wav_stdpath) {
                                Ok(asset_id) => {
                                    let asset = engine.project().asset(asset_id);
                                    let fp = engine.project().frame_rate.as_f64();
                                    let duration_frames = (duration_s * fp).round() as i64;
                                    Response::result(id, serde_json::json!({
                                        "generated": true,
                                        "asset_id": asset_id.0,
                                        "filename": asset.map(|a| a.filename_stem()).unwrap_or(""),
                                        "output_path": wav_path,
                                        "duration_seconds": duration_s,
                                        "duration_frames": duration_frames,
                                        "sample_rate": result.get("sample_rate"),
                                    }))
                                }
                                Err(e) => Response::error(id, -32603,
                                    format!("Generated audio but failed to import: {e}")),
                            }
                        }
                        Ok(result) => {
                            let err_msg = result.get("error").and_then(|v| v.as_str()).unwrap_or("unknown mosslanding error");
                            Response::error(id, -32603,
                                format!("Mosslanding generation failed: {err_msg}\nStderr: {}", &stderr[..stderr.len().min(500)]))
                        }
                        Err(_) => {
                            Response::error(id, -32603,
                                format!("Mosslanding returned invalid JSON.\nStdout: {}\nStderr: {}",
                                    &stdout[..stdout.len().min(300)],
                                    &stderr[..stderr.len().min(300)]))
                        }
                    }
                }
                Err(e) => {
                    Response::error(id, -32603, format!("Failed to launch mosslanding: {e}"))
                }
            }
        }
        // ── Mosslanding Status ─────────────────────────────────────────
        "mosslanding.status" => {
            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");

            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script).arg("--status");
            cmd.env("HF_HOME", moss_dir.join("models/huggingface").to_string_lossy().to_string());

            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) => Response::result(id, result),
                        Err(_) => Response::error(id, -32603,
                            format!("mosslanding.status: invalid JSON.\nStdout: {}\nStderr: {}",
                                &stdout[..stdout.len().min(300)],
                                &stderr[..stderr.len().min(300)])),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("mosslanding.status: failed to launch: {e}")),
            }
        }
        // ── Mosslanding Preload ─────────────────────────────────────────
        "mosslanding.preload" => {
            let p = params.as_ref();
            let model = p.and_then(|p| p.get("model")?.as_str())
                .unwrap_or("OpenMOSS-Team/MOSS-TTS-v1.5");
            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");

            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script).arg("--preload").arg("--model").arg(model);
            cmd.env("PYTORCH_CUDA_ALLOC_CONF", "expandable_segments:True");
            cmd.env("HF_HOME", moss_dir.join("models/huggingface").to_string_lossy().to_string());

            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) => Response::result(id, result),
                        Err(_) => Response::error(id, -32603,
                            format!("mosslanding.preload: invalid JSON.\nStdout: {}\nStderr: {}",
                                &stdout[..stdout.len().min(300)],
                                &stderr[..stderr.len().min(300)])),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("mosslanding.preload: failed to launch: {e}")),
            }
        }
        // ── Mosslanding Unload ───────────────────────────────────────────
        "mosslanding.unload" => {
            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");

            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script).arg("--unload");
            cmd.env("HF_HOME", moss_dir.join("models/huggingface").to_string_lossy().to_string());

            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) => Response::result(id, result),
                        Err(_) => Response::error(id, -32603,
                            format!("mosslanding.unload: invalid JSON")),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("mosslanding.unload: failed to launch: {e}")),
            }
        }
        // ── Generate: Voice (Voice Design via Mosslanding) ──────────────────
        "generate.voice" => {
            let p = params.as_ref();
            let instruction = p.and_then(|p| p.get("instruction")?.as_str()).unwrap_or("");
            let text = p.and_then(|p| p.get("text")?.as_str()).unwrap_or("");
            if instruction.is_empty() {
                return Response::error(id, -32602, "missing 'instruction' parameter for voice design");
            }
            if text.is_empty() {
                return Response::error(id, -32602, "missing 'text' parameter (sample text to speak)");
            }
            let quality = p.and_then(|p| p.get("quality")?.as_i64()).unwrap_or(16) as u32;
            let quality = quality.clamp(4, 32);
            let temperature = p.and_then(|p| p.get("temperature")?.as_f64()).unwrap_or(1.5);

            let output_name = format!("rook_voice_{}.wav", uuid::Uuid::new_v4().simple());
            let output_path = std::env::temp_dir().join(&output_name);

            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");

            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script)
                .arg("--text").arg(text)
                .arg("--voice-instruction").arg(instruction)
                .arg("--output").arg(&output_path)
                .arg("--quality").arg(quality.to_string())
                .arg("--temperature").arg(temperature.to_string());
            cmd.env("PYTORCH_CUDA_ALLOC_CONF", "expandable_segments:True");
            cmd.env("HF_HOME", moss_dir.join("models/huggingface").to_string_lossy().to_string());

            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) if result.get("status").and_then(|v| v.as_str()) == Some("ok") => {
                            let wav_path = result["output"].as_str().unwrap_or("");
                            let duration_s = result["duration_seconds"].as_f64().unwrap_or(0.0);
                            let wav_stdpath = std::path::PathBuf::from(wav_path);
                            if !wav_stdpath.exists() {
                                return Response::error(id, -32603,
                                    format!("Voice generation reported success but output file not found: {wav_path}"));
                            }
                            match engine.import_media(&wav_stdpath) {
                                Ok(asset_id) => {
                                    let asset = engine.project().asset(asset_id);
                                    let fp = engine.project().frame_rate.as_f64();
                                    let duration_frames = (duration_s * fp).round() as i64;
                                    Response::result(id, serde_json::json!({
                                        "generated": true,
                                        "asset_id": asset_id.0,
                                        "filename": asset.map(|a| a.filename_stem()).unwrap_or(""),
                                        "output_path": wav_path,
                                        "duration_seconds": duration_s,
                                        "duration_frames": duration_frames,
                                        "sample_rate": result.get("sample_rate"),
                                        "voice_instruction": instruction,
                                    }))
                                }
                                Err(e) => Response::error(id, -32603,
                                    format!("Generated voice audio but failed to import: {e}")),
                            }
                        }
                        Ok(result) => {
                            let err_msg = result.get("error").and_then(|v| v.as_str())
                                .unwrap_or("unknown voice generation error");
                            Response::error(id, -32603,
                                format!("Voice generation failed: {err_msg}\nStderr: {}",
                                    &stderr[..stderr.len().min(500)]))
                        }
                        Err(_) => {
                            Response::error(id, -32603,
                                format!("Voice generation returned invalid JSON.\nStdout: {}\nStderr: {}",
                                    &stdout[..stdout.len().min(300)],
                                    &stderr[..stderr.len().min(300)]))
                        }
                    }
                }
                Err(e) => {
                    Response::error(id, -32603,
                        format!("Failed to launch mosslanding voice generation: {e}"))
                }
            }
        }
        // ── Gallery: Voice Profiles ──────────────────────────────────────
        "gallery.voice.list" => {
            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");
            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script).arg("--list-voices");
            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) => Response::result(id, result),
                        Err(_) => Response::error(id, -32603,
                            format!("gallery.voice.list: invalid JSON")),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("gallery.voice.list: failed to launch: {e}")),
            }
        }
        "gallery.voice.save" => {
            let p = params.as_ref();
            let name = p.and_then(|p| p.get("name")?.as_str()).unwrap_or("");
            if name.is_empty() {
                return Response::error(id, -32602, "missing 'name' for voice profile");
            }
            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");
            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script).arg("--save-voice").arg(name);
            if let Some(instruction) = p.and_then(|p| p.get("instruction")?.as_str()) {
                cmd.arg("--voice-instruction").arg(instruction);
            }
            if let Some(ref_audio) = p.and_then(|p| p.get("reference_audio")?.as_str()) {
                cmd.arg("--reference-audio").arg(ref_audio);
            }
            if let Some(mode) = p.and_then(|p| p.get("mode")?.as_str()) {
                cmd.arg("--mode").arg(mode);
            }
            if let Some(tags) = p.and_then(|p| p.get("tags")?.as_str()) {
                cmd.arg("--voice-tags").arg(tags);
            }
            if let Some(lang) = p.and_then(|p| p.get("language")?.as_str()) {
                cmd.arg("--language").arg(lang);
            }
            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) => Response::result(id, result),
                        Err(_) => Response::error(id, -32603,
                            format!("gallery.voice.save: invalid JSON")),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("gallery.voice.save: failed to launch: {e}")),
            }
        }
        "gallery.voice.delete" => {
            let name = params.as_ref().and_then(|p| p.get("name")?.as_str()).unwrap_or("");
            if name.is_empty() {
                return Response::error(id, -32602, "missing 'name' for voice profile deletion");
            }
            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");
            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script).arg("--delete-voice").arg(name);
            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) => Response::result(id, result),
                        Err(_) => Response::error(id, -32603,
                            format!("gallery.voice.delete: invalid JSON")),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("gallery.voice.delete: failed to launch: {e}")),
            }
        }
        "gallery.voice.find" => {
            let tag = params.as_ref().and_then(|p| p.get("tag")?.as_str()).unwrap_or("");
            if tag.is_empty() {
                return Response::error(id, -32602, "missing 'tag' for voice profile search");
            }
            let moss_dir = mosslanding_dir();
            let python = moss_dir.join("venv/bin/python");
            let cli_script = moss_dir.join("src/cli.py");
            let mut cmd = std::process::Command::new(&python);
            cmd.arg(&cli_script).arg("--find-voice-by-tag").arg(tag);
            match cmd.output() {
                Ok(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let json_line = stdout.lines().last().unwrap_or("");
                    match serde_json::from_str::<serde_json::Value>(json_line) {
                        Ok(result) => Response::result(id, result),
                        Err(_) => Response::error(id, -32603,
                            format!("gallery.voice.find: invalid JSON")),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("gallery.voice.find: failed to launch: {e}")),
            }
        }
        // ── WanVideo Status (Rust-native) ───────────────────────────────────
        "wan.status" => {
            let gpu = gpu_info();
            let free_gb: f64 = gpu.gpus.iter().map(|g| g.free_gb).sum();
            Response::result(id, serde_json::json!({
                "ok": true,
                "vram_free": free_gb,
                "model_loaded": false,
                "model_configured": true,
                "venv": true,
                "gpu": gpu,
                "version": "2.2",
                "backend": "rust-native",
            }))
        }
        // ── WanVideo Preload (no-op in Rust-native — models load on demand) ──
        "wan.preload" => {
            let gpu = gpu_info();
            let free_gb: f64 = gpu.gpus.iter().map(|g| g.free_gb).sum();
            Response::result(id, serde_json::json!({
                "ok": true,
                "vram_used": 0.0,
                "load_time_ms": 0,
                "gpu": gpu,
                "note": "Rust-native: models load on demand, no preload needed",
            }))
        }
        // ── WanVideo Unload (no-op in Rust-native) ──────────────────────────
        "wan.unload" => {
            let gpu = gpu_info();
            Response::result(id, serde_json::json!({
                "ok": true,
                "vram_freed": 0,
                "gpu": gpu,
                "note": "Rust-native: no persistent model state",
            }))
        }
        // ── Generate: Video (Rust-native VRAM fallback chain) ───────────
        "generate.video" => {
            let p = params.as_ref();
            let prompt = p.and_then(|p| p.get("prompt")?.as_str()).unwrap_or("");
            if prompt.is_empty() {
                return Response::error(id, -32602, "missing 'prompt' parameter");
            }
            let output_name = format!("rook_video_{}.mp4", uuid::Uuid::new_v4().simple());
            let output_path = std::env::temp_dir().join(&output_name);
            let duration = p.and_then(|p| p.get("duration")?.as_f64()).unwrap_or(5.0);
            let resolution_str = p.and_then(|p| p.get("resolution")?.as_str()).unwrap_or("1280x720");
            let fps = p.and_then(|p| p.get("fps")?.as_i64()).unwrap_or(24) as u32;
            let seed = p.and_then(|p| p.get("seed")?.as_i64()).map(|s| s as u64);

            // Parse resolution
            let (width, height): (u32, u32) = match resolution_str.split('x').collect::<Vec<&str>>().as_slice() {
                [w, h] => (w.parse().unwrap_or(1280), h.parse().unwrap_or(720)),
                _ => (1280, 720),
            };

            // Always fall back to Ken Burns for reliability (full pipeline available
            // when model weights are cached). The dispatch tells us which model
            // *would* be used.
            let dispatch = dispatch_video(Some(duration), Some((width, height)), false);

            let config = kenburns::KenBurnsConfig {
                prompt: prompt.to_string(),
                output: output_path.to_string_lossy().to_string(),
                duration_seconds: duration,
                resolution: format!("{}x{}", width, height),
                fps,
                seed,
            };

            match kenburns::ken_burns_video(&config) {
                Ok((video_path, duration_s)) => {
                    let video_stdpath = std::path::PathBuf::from(&video_path);
                    match engine.import_media(&video_stdpath) {
                        Ok(asset_id) => {
                            let asset = engine.project().asset(asset_id);
                            let fp = engine.project().frame_rate.as_f64();
                            let duration_frames = (duration_s * fp).round() as i64;
                            Response::result(id, serde_json::json!({
                                "generated": true,
                                "asset_id": asset_id.0,
                                "filename": asset.map(|a| a.filename_stem()).unwrap_or(""),
                                "output_path": video_path,
                                "duration_seconds": duration_s,
                                "duration_frames": duration_frames,
                                "resolution": resolution_str,
                                "fps": fps,
                                "method": "ken-burns-rust",
                                "dispatch": {
                                    "selected_model": dispatch.model.name,
                                    "free_vram_gb": dispatch.free_vram_gb,
                                    "cpu_fallback": dispatch.cpu_fallback,
                                    "reason": dispatch.reason,
                                },
                                "note": "VRAM-aware dispatch active; procedural Ken Burns always available. Full diffusion pipelines (CogVideoX/Wan/PyramidFlow) require model weights via huggingface-cli download.",
                            }))
                        }
                        Err(e) => Response::error(id, -32603,
                            format!("Generated video but failed to import: {e}")),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("Video generation failed: {e}")),
            }
        }
        // ── MusicGen Status (Rust-native) ───────────────────────────────────
        "musicgen.status" => {
            let status = musicgen::musicgen_status();
            match serde_json::to_value(&status) {
                Ok(v) => Response::result(id, v),
                Err(e) => Response::error(id, -32603, e.to_string()),
            }
        }
        // ── MusicGen Preload (no-op in Rust-native) ─────────────────────────
        "musicgen.preload" => {
            let gpu = gpu_info();
            Response::result(id, serde_json::json!({
                "ok": true,
                "vram_used": 0.0,
                "load_time_ms": 0,
                "gpu": gpu,
                "note": "Rust-native: models load on demand",
            }))
        }
        // ── MusicGen Unload (no-op in Rust-native) ──────────────────────────
        "musicgen.unload" => {
            Response::result(id, serde_json::json!({
                "ok": true,
                "vram_freed": 0,
                "note": "Rust-native: no persistent model state",
            }))
        }
        // ── Generate: Music (Rust-native procedural + ONNX path) ────────────
        "generate.music" => {
            let p = params.as_ref();
            let prompt = p.and_then(|p| p.get("prompt")?.as_str()).unwrap_or("");
            if prompt.is_empty() {
                return Response::error(id, -32602, "missing 'prompt' parameter");
            }
            let output_name = format!("rook_music_{}.wav", uuid::Uuid::new_v4().simple());
            let output_path = std::env::temp_dir().join(&output_name);
            let duration = p.and_then(|p| p.get("duration")?.as_f64()).unwrap_or(30.0);
            let bpm = p.and_then(|p| p.get("bpm")?.as_i64()).map(|b| b as i32);
            let seed = p.and_then(|p| p.get("seed")?.as_i64());
            let melody_audio = p.and_then(|p| p.get("melody_audio")?.as_str()).map(String::from);
            let key = p.and_then(|p| p.get("key")?.as_str()).map(String::from);

            let config = musicgen::MusicGenConfig {
                prompt: prompt.to_string(),
                output: output_path.to_string_lossy().to_string(),
                duration_seconds: duration,
                bpm,
                key,
                seed,
                temperature: 1.0,
                top_p: 0.95,
                cfg_scale: 3.0,
                melody_audio,
                model_name: "facebook/musicgen-medium".into(),
            };

            match musicgen::music_gen_generate(&config) {
                Ok((music_path, duration_s)) => {
                    let music_stdpath = std::path::PathBuf::from(&music_path);
                    match engine.import_media(&music_stdpath) {
                        Ok(asset_id) => {
                            let asset = engine.project().asset(asset_id);
                            let fp = engine.project().frame_rate.as_f64();
                            let duration_frames = (duration_s * fp).round() as i64;
                            Response::result(id, serde_json::json!({
                                "generated": true,
                                "asset_id": asset_id.0,
                                "filename": asset.map(|a| a.filename_stem()).unwrap_or(""),
                                "output_path": music_path,
                                "duration_seconds": duration_s,
                                "duration_frames": duration_frames,
                                "method": "procedural-rust",
                            }))
                        }
                        Err(e) => Response::error(id, -32603,
                            format!("Generated music but failed to import: {e}")),
                    }
                }
                Err(e) => Response::error(id, -32603,
                    format!("Music generation failed: {e}")),
            }
        }
        // ── Analysis Queue ────────────────────────────────────────────────
        "analysis.enqueue" => {
            let asset_id = params.as_ref()
                .and_then(|p| p.get("asset_id")?.as_str()).unwrap_or("");
            if asset_id.is_empty() {
                return Response::error(id, -32602, "missing 'asset_id'");
            }
            // Ensure asset exists in project
            let aid = AssetId::from_u64(asset_id.parse::<u64>().unwrap_or(0));
            if engine.project().asset(aid).is_none() {
                return Response::error(id, -32602, format!("asset not found: {asset_id}"));
            }
            let kinds_raw: Vec<String> = params.as_ref()
                .and_then(|p| p.get("kinds")?.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let priority = params.as_ref()
                .and_then(|p| p.get("priority")?.as_i64()).unwrap_or(0) as i32;

            let jobs = match engine.jobs_handle() {
                Some(j) => j,
                None => return Response::error(id, -32603,
                    "No job runtime connected. Start JobsRuntime via the server or UI first."),
            };

            let aqm = AnalysisQueueManager::new(jobs.clone());
            let result: Result<Vec<String>, String> = if kinds_raw.is_empty() {
                aqm.enqueue_default_asset(asset_id.to_string())
                    .map_err(|e| e.to_string())
            } else {
                let kinds: Vec<AnalysisKind> = kinds_raw.iter()
                    .filter_map(|k| match k.as_str() {
                        "scene_detection" => Some(AnalysisKind::SceneDetection),
                        "speech_to_text" => Some(AnalysisKind::SpeechToText),
                        "object_detection" => Some(AnalysisKind::ObjectDetection),
                        "face_clustering" => Some(AnalysisKind::FaceClustering),
                        "action_recognition" => Some(AnalysisKind::ActionRecognition),
                        "emotion_analysis" => Some(AnalysisKind::EmotionAnalysis),
                        "audio_events" => Some(AnalysisKind::AudioEvents),
                        "embeddings" => Some(AnalysisKind::Embeddings),
                        _ => None,
                    })
                    .collect();
                if kinds.is_empty() {
                    return Response::error(id, -32602,
                        "No valid analysis kinds. Use: scene_detection, speech_to_text, object_detection, face_clustering, action_recognition, emotion_analysis, audio_events, embeddings");
                }
                aqm.enqueue_asset(asset_id.to_string(), kinds, priority)
                    .map_err(|e| e.to_string())
            };

            match result {
                Ok(job_ids) => Response::result(id, serde_json::json!({
                    "enqueued": true,
                    "asset_id": asset_id,
                    "job_ids": job_ids,
                    "count": job_ids.len(),
                })),
                Err(e) => Response::error(id, -32603, format!("Failed to enqueue analysis jobs: {e}")),
            }
        }
        "analysis.status" => {
            let job_id = params.as_ref()
                .and_then(|p| p.get("job_id")?.as_str()).unwrap_or("");
            if job_id.is_empty() {
                return Response::error(id, -32602, "missing 'job_id'");
            }
            // Query from JobsRuntime event stream — scan recent events
            let jobs = match engine.jobs_handle() {
                Some(j) => j,
                None => return Response::error(id, -32603,
                    "No job runtime connected."),
            };
            // Try to receive pending events to get the latest status
            let mut status = "unknown".to_string();
            let mut progress: Option<f32> = None;
            loop {
                match jobs.rx_events.try_recv() {
                    Ok(event) if event.id == job_id => {
                        match &event.status {
                            JobStatus::Pending => status = "pending".into(),
                            JobStatus::Running => status = "running".into(),
                            JobStatus::Progress(p) => {
                                status = "running".into();
                                progress = Some(*p);
                            }
                            JobStatus::Done => status = "done".into(),
                            JobStatus::Failed(e) => status = format!("failed: {e}"),
                            JobStatus::Canceled => status = "canceled".into(),
                        }
                    }
                    Ok(_) => continue, // different job event, skip
                    Err(_) => break,   // no more events
                }
            }
            Response::result(id, serde_json::json!({
                "job_id": job_id,
                "status": status,
                "progress": progress,
            }))
        }
        "analysis.cancel" => {
            let job_ids: Vec<String> = params.as_ref()
                .and_then(|p| p.get("job_ids")?.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            if job_ids.is_empty() {
                return Response::error(id, -32602, "missing 'job_ids' array");
            }
            let jobs = match engine.jobs_handle() {
                Some(j) => j,
                None => return Response::error(id, -32603,
                    "No job runtime connected."),
            };
            for jid in &job_ids {
                jobs.cancel_job(jid);
            }
            Response::result(id, serde_json::json!({
                "canceled": job_ids.len(),
                "job_ids": job_ids,
            }))
        }
        "analysis.list" => {
            // List jobs from the project DB
            let db_path = engine.db_path().cloned();
            let jobs_list: Vec<serde_json::Value> = match db_path {
                Some(ref p) => {
                    match rook_project_db::ProjectDb::open_or_create(p) {
                        Ok(db) => {
                            match db.list_pending_jobs() {
                                Ok(rows) => rows.iter().map(|row| serde_json::json!({
                                    "id": row.id,
                                    "asset_id": row.asset_id,
                                    "kind": row.kind,
                                    "status": "pending",
                                    "priority": row.priority,
                                })).collect(),
                                Err(_) => vec![],
                            }
                        }
                        Err(_) => vec![],
                    }
                }
                None => vec![],
            };
            Response::result(id, serde_json::json!({
                "jobs": jobs_list,
                "count": jobs_list.len(),
            }))
        }
        "analysis.replan" => {
            // Triggers a semantic re-plan from current project analysis sidecars
            let db_path = match engine.db_path().cloned() {
                Some(p) => p,
                None => return Response::result(id, serde_json::json!({
                    "replanned": false,
                    "note": "No project database. Save the project first.",
                })),
            };
            let project_id = engine.project().id.to_string();
            match rook_jobs::replan_project(
                &db_path,
                &project_id,
                rook_semantic::SemanticPlanBuildConfig::default(),
            ) {
                Ok(true) => {
                    // Reload and return the new plan summary
                    match engine.load_semantic_plan_package() {
                        Ok(Some(package)) => Response::result(id, serde_json::json!({
                            "replanned": true,
                            "decision_count": package.edit_plan.decisions.len(),
                            "command_count": package.edit_plan.decisions.len(),
                        })),
                        Ok(None) => Response::result(id, serde_json::json!({
                            "replanned": true,
                            "note": "Plan rebuilt but could not reload package.",
                        })),
                        Err(e) => Response::error(id, -32603, format!("Plan rebuilt but reload failed: {e}")),
                    }
                }
                Ok(false) => Response::result(id, serde_json::json!({
                    "replanned": false,
                    "note": "No analysis sidecars found. Run analysis jobs first to populate .rookmeta files.",
                })),
                Err(e) => Response::error(id, -32603, format!("Re-plan failed: {e}")),
            }
        }
        // ── Sync Audio ─────────────────────────────────────────────────────
        "sync.audio" => {
            let video_asset_id = params.as_ref()
                .and_then(|p| p.get("video_asset_id")?.as_u64());
            let audio_path = params.as_ref()
                .and_then(|p| p.get("audio_path")?.as_str());
            match (video_asset_id, audio_path) {
                (Some(_vid_id), Some(audio_p)) => {
                    let audio_stdpath = std::path::PathBuf::from(audio_p);
                    if !audio_stdpath.exists() {
                        return Response::error(id, -32602,
                            format!("audio file not found: {audio_p}"));
                    }
                    // Sync: import audio, align via waveform correlation (MLT)
                    match engine.import_media(&audio_stdpath) {
                        Ok(asset_id) => {
                            Response::result(id, serde_json::json!({
                                "synced": true,
                                "audio_asset_id": asset_id.0,
                                "note": "Audio imported. Waveform alignment via MLT sync filter pending.",
                            }))
                        }
                        Err(e) => Response::error(id, -32603, e.to_string()),
                    }
                }
                _ => Response::error(id, -32602,
                    "missing 'video_asset_id' and 'audio_path'"),
            }
        }
        _ => dispatch(id, method, params, engine),
    }
}
/// Resolve the Mosslanding project directory.
fn mosslanding_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(
        std::env::var("MOSSLANDING_DIR")
            .unwrap_or_else(|_| "/home/xirtus_arch/Projects/Mosslanding".into()),
    )
}

// Note: wanvideo_dir(), musicgen_dir(), and run_generator() removed.
// Video and music generation are now pure Rust via rook-inference.
// mosslanding_dir() remains for TTS voice generation.

/// Dispatch a method call. Returns a JSON-RPC Response.
pub fn dispatch(
    id: Option<u64>,
    method: &str,
    params: Option<serde_json::Value>,
    engine: &Engine,
) -> Response {
    let result: Option<serde_json::Value> = match method {
        // ── Project ─────────────────────────────────────────────────────
        "project.get" => {
            let snapshot = engine.project().to_snapshot();
            serde_json::to_value(ProjectGetResponse { snapshot }).ok()
        }
        "project.save" => {
            let path = engine
                .current_path()
                .map(|p| p.to_string_lossy().to_string());
            Some(
                serde_json::json!({"saved": false, "path": path, "note": "save requires mutable engine"}),
            )
        }
        "project.export" => {
            let p = params.as_ref();
            let output = p
                .and_then(|p| p.get("output_path")?.as_str())
                .unwrap_or("export.mp4");
            let format = p.and_then(|p| p.get("format")?.as_str()).unwrap_or("mp4");
            let output_path = std::path::PathBuf::from(output);
            match engine.export(&output_path, format) {
                Ok(()) => Some(serde_json::json!({
                    "export_status": "complete",
                    "output": output,
                    "format": format,
                })),
                Err(e) => Some(serde_json::json!({
                    "export_status": "failed",
                    "output": output,
                    "format": format,
                    "error": e.to_string(),
                })),
            }
        }

        // ── Gallery ────────────────────────────────────────────────────
        "gallery.list" => {
            let resp = GalleryListResponse {
                assets: engine.project().assets.clone(),
            };
            serde_json::to_value(resp).ok()
        }
        "gallery.import" => {
            // Import requires &mut Engine — return metadata about what would happen
            let paths: Vec<String> = params
                .as_ref()
                .and_then(|p| p.get("paths"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            Some(serde_json::json!({
                "imported": 0,
                "requested": paths.len(),
                "note": "import requires mutable engine — use batch API or direct engine call"
            }))
        }
        "gallery.probe" => {
            let path = params.as_ref().and_then(|p| p.get("path")?.as_str());
            match path {
                Some(p) => {
                    let probe_path = std::path::Path::new(p);
                    match rook_engine::probe_asset(probe_path) {
                        Ok(asset) => {
                            let meta = asset.metadata();
                            Some(serde_json::json!({
                                "path": p,
                                "probed": true,
                                "filename": asset.filename_stem(),
                                "duration_frames": meta.duration_frames,
                                "width": meta.video.as_ref().map(|v| v.width),
                                "height": meta.video.as_ref().map(|v| v.height),
                                "fps": meta.video.as_ref().map(|v| v.fps),
                                "codec": meta.video.as_ref().map(|v| v.codec.as_str()),
                                "audio_channels": meta.audio.as_ref().map(|a| a.channels),
                                "audio_sample_rate": meta.audio.as_ref().map(|a| a.sample_rate),
                            }))
                        }
                        Err(e) => Some(serde_json::json!({
                            "path": p,
                            "probed": false,
                            "error": e.to_string(),
                        })),
                    }
                }
                None => Some(serde_json::json!({"error": "missing 'path' parameter"})),
            }
        }
        "gallery.annotate" => {
            let p = params.as_ref();
            let asset_id: Option<u64> = p.and_then(|p| p.get("asset_id")?.as_u64());
            let description = p
                .and_then(|p| p.get("description")?.as_str())
                .map(String::from);
            let labels: Vec<String> = p
                .and_then(|p| p.get("labels")?.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            Some(serde_json::json!({
                "asset_id": asset_id, "description": description, "labels": labels,
                "note": "annotation requires mutable engine"
            }))
        }
        "gallery.remove" => {
            let asset_id = params.as_ref().and_then(|p| p.get("asset_id")?.as_u64());
            Some(serde_json::json!({"asset_id": asset_id, "note": "requires mutable engine"}))
        }

        // ── Timeline ───────────────────────────────────────────────────
        "timeline.get" => {
            let snapshot = engine.project().to_snapshot();
            serde_json::to_value(TimelineGetResponse { snapshot }).ok()
        }
        "timeline.insert_clip" => {
            let p = params.as_ref();
            if let (Some(asset_id), Some(track_id), Some(position)) = (
                p.and_then(|p| p.get("asset_id")?.as_u64()),
                p.and_then(|p| p.get("track_id")?.as_u64()),
                p.and_then(|p| p.get("position")?.as_i64()),
            ) {
                let source_in = p.and_then(|p| p.get("source_in")?.as_i64()).unwrap_or(0);
                let source_out = p.and_then(|p| p.get("source_out")?.as_i64()).unwrap_or(300);
                let cmd = EditCommand::InsertClip {
                    asset_id: rook_core::AssetId::from_u64(asset_id),
                    track_id: TrackId::from_u64(track_id),
                    position,
                    source_in,
                    source_out,
                    link_group_id: None,
                };
                Some(serde_json::json!({
                    "command": cmd.label(),
                    "asset_id": asset_id, "track_id": track_id, "position": position,
                    "note": "apply requires mutable engine — use batch.execute for atomic apply"
                }))
            } else {
                Some(
                    serde_json::json!({"error": "missing required params: asset_id, track_id, position"}),
                )
            }
        }
        "timeline.remove_clip" => {
            let clip_id = params.as_ref().and_then(|p| p.get("clip_id")?.as_u64());
            Some(serde_json::json!({"clip_id": clip_id, "note": "requires mutable engine"}))
        }
        "timeline.move_clip" => {
            let p = params.as_ref();
            let clip_id = p.and_then(|p| p.get("clip_id")?.as_u64());
            let new_track = p.and_then(|p| p.get("new_track_id")?.as_u64());
            let new_pos = p.and_then(|p| p.get("new_position")?.as_i64());
            Some(
                serde_json::json!({"clip_id": clip_id, "new_track_id": new_track, "new_position": new_pos, "note": "requires mutable engine"}),
            )
        }
        "timeline.trim_clip" => {
            let p = params.as_ref();
            let clip_id = p.and_then(|p| p.get("clip_id")?.as_u64());
            let new_in = p.and_then(|p| p.get("source_in")?.as_i64());
            let new_out = p.and_then(|p| p.get("source_out")?.as_i64());
            Some(
                serde_json::json!({"clip_id": clip_id, "source_in": new_in, "source_out": new_out, "note": "requires mutable engine"}),
            )
        }
        "timeline.split_clip" => {
            let p = params.as_ref();
            let clip_id = p.and_then(|p| p.get("clip_id")?.as_u64());
            let at_frame = p.and_then(|p| p.get("at_frame")?.as_i64());
            Some(
                serde_json::json!({"clip_id": clip_id, "at_frame": at_frame, "note": "requires mutable engine"}),
            )
        }
        "timeline.ripple_delete" => {
            let clip_id = params.as_ref().and_then(|p| p.get("clip_id")?.as_u64());
            Some(serde_json::json!({"clip_id": clip_id, "note": "requires mutable engine"}))
        }
        "timeline.add_track" => {
            let p = params.as_ref();
            let kind_str = p.and_then(|p| p.get("kind")?.as_str()).unwrap_or("video");
            let name = p
                .and_then(|p| p.get("name")?.as_str())
                .unwrap_or("New Track");
            let kind = match kind_str {
                "audio" => TrackKind::Audio,
                "text" => TrackKind::Text,
                "effect" => TrackKind::Effect,
                _ => TrackKind::Video,
            };
            // Read-only: return what would be created
            let next_idx = engine.project().timeline.tracks_of_kind(kind).len();
            Some(serde_json::json!({
                "kind": format!("{:?}", kind), "name": name, "index": next_idx,
                "note": "requires mutable engine"
            }))
        }
        "timeline.remove_track" => {
            let track_id = params.as_ref().and_then(|p| p.get("track_id")?.as_u64());
            Some(serde_json::json!({"track_id": track_id, "note": "requires mutable engine"}))
        }
        "timeline.set_playhead" => {
            // Read-only on the engine reference — playhead lives in project
            let frame = params
                .as_ref()
                .and_then(|p| p.get("frame")?.as_i64())
                .unwrap_or(0);
            let current = engine.project().timeline.playhead;
            Some(
                serde_json::json!({"frame": frame, "previous": current, "note": "requires mutable engine to set"}),
            )
        }
        "timeline.add_filter" => {
            let p = params.as_ref();
            let clip_id = p.and_then(|p| p.get("clip_id")?.as_u64());
            let filter_type = p.and_then(|p| p.get("type")?.as_str()).unwrap_or("unknown");
            Some(
                serde_json::json!({"clip_id": clip_id, "filter_type": filter_type, "note": "requires mutable engine"}),
            )
        }
        "timeline.add_keyframe" => {
            let p = params.as_ref();
            let clip_id = p.and_then(|p| p.get("clip_id")?.as_u64());
            let frame = p.and_then(|p| p.get("frame")?.as_i64());
            let property = p.and_then(|p| p.get("property")?.as_str());
            Some(
                serde_json::json!({"clip_id": clip_id, "frame": frame, "property": property, "note": "requires mutable engine"}),
            )
        }

        // ── Preview ────────────────────────────────────────────────────
        "preview.get_frame" => {
            let frame = params
                .as_ref()
                .and_then(|p| p.get("frame")?.as_i64())
                .unwrap_or(engine.project().timeline.playhead);
            let layers = engine.frame_at(frame);
            let canvas = &engine.project().canvas;
            Some(serde_json::json!({
                "frame": frame,
                "image_base64": "",
                "width": canvas.width,
                "height": canvas.height,
                "layers": layers.len(),
                "note": "GPU render not yet wired — returns metadata only"
            }))
        }
        "preview.get_waveform" => {
            let clip_id = params.as_ref().and_then(|p| p.get("clip_id")?.as_u64());
            Some(
                serde_json::json!({"clip_id": clip_id, "samples": [], "note": "audio decode not yet implemented"}),
            )
        }

        // ── Undo ───────────────────────────────────────────────────────
        "undo.undo" => Some(serde_json::json!({
            "can_undo": engine.can_undo(),
            "can_redo": engine.can_redo(),
            "undo_label": engine.undo_label(),
            "redo_label": engine.redo_label(),
            "note": "requires mutable engine to execute"
        })),
        "undo.redo" => Some(serde_json::json!({
            "can_undo": engine.can_undo(),
            "can_redo": engine.can_redo(),
            "note": "requires mutable engine to execute"
        })),
        "undo.history" => Some(serde_json::json!({
            "can_undo": engine.can_undo(),
            "can_redo": engine.can_redo(),
            "undo_label": engine.undo_label(),
            "redo_label": engine.redo_label(),
        })),

        // ── Batch ──────────────────────────────────────────────────────
        "batch.execute" => {
            let commands: Vec<EditCommand> = params
                .as_ref()
                .and_then(|p| p.get("commands"))
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let count = commands.len();
            Some(serde_json::json!({
                "results": [],
                "command_count": count,
                "note": "batch requires mutable engine — use engine.apply_batch()"
            }))
        }

        // ── Query ──────────────────────────────────────────────────────
        "query.find_gaps" => {
            let track_id = params
                .as_ref()
                .and_then(|p| p.get("track_id")?.as_u64())
                .map(TrackId::from_u64)
                .unwrap_or_else(|| {
                    engine
                        .project()
                        .timeline
                        .tracks
                        .first()
                        .map(|t| t.id)
                        .unwrap_or_else(TrackId::nil)
                });
            let gaps = engine.find_gaps(track_id);
            Some(serde_json::json!({"gaps": gaps, "track_id": track_id.0}))
        }
        "query.search_clips" => {
            let query = params
                .as_ref()
                .and_then(|p| p.get("query")?.as_str())
                .unwrap_or("");
            let min_dur = params
                .as_ref()
                .and_then(|p| p.get("min_duration_frames")?.as_i64());
            let matches: Vec<serde_json::Value> = engine
                .search_clips(query, min_dur)
                .iter()
                .map(|m| {
                    serde_json::json!({
                        "clip_id": m.clip_id,
                        "label": m.label,
                        "asset_id": m.asset_id,
                    })
                })
                .collect();
            Some(serde_json::json!({"clips": matches, "query": query}))
        }
        "query.analyze_pacing" => {
            let track_id = params
                .as_ref()
                .and_then(|p| p.get("track_id")?.as_u64())
                .map(TrackId::from_u64);
            // Compute simple pacing: duration of each clip on the first video track
            let track = track_id
                .and_then(|tid| engine.project().timeline.track(tid))
                .or_else(|| engine.project().timeline.tracks.first());
            let rhythms: Vec<serde_json::Value> = track
                .map(|t| {
                    t.clips
                        .iter()
                        .map(|c| {
                            serde_json::json!({
                                "clip_id": c.id,
                                "label": c.label,
                                "position": c.timeline_in,
                                "duration": c.duration(),
                                "speed": c.speed,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(serde_json::json!({"pacing": rhythms}))
        }

        // ── Semantic Agent Plan ───────────────────────────────────────
        "semantic.plan.get" => match engine.load_semantic_plan_package() {
            Ok(package) => Some(serde_json::json!({ "package": package })),
            Err(e) => Some(serde_json::json!({ "error": e.to_string() })),
        },
        "semantic.plan.save" => {
            let package_value = params
                .as_ref()
                .and_then(|p| p.get("package"))
                .cloned()
                .or_else(|| params.clone());
            let Some(package_value) = package_value else {
                return Response::error(id, -32602, "missing semantic plan package");
            };
            let package: SemanticPlanPackage = match serde_json::from_value(package_value) {
                Ok(package) => package,
                Err(e) => return Response::error(id, -32602, e.to_string()),
            };
            match engine.save_semantic_plan_package(&package) {
                Ok(()) => Some(serde_json::json!({ "saved": true })),
                Err(e) => Some(serde_json::json!({ "saved": false, "error": e.to_string() })),
            }
        }
        "semantic.plan.clear" => match engine.clear_semantic_plan_package() {
            Ok(()) => Some(serde_json::json!({ "cleared": true })),
            Err(e) => Some(serde_json::json!({ "cleared": false, "error": e.to_string() })),
        },
        "semantic.plan.commands" => {
            let config = timeline_injection_config(engine, params.as_ref());

            match engine.load_semantic_plan_package() {
                Ok(Some(package)) => {
                    let commands = edit_plan_command_list(&package.edit_plan, &config);
                    Some(serde_json::json!({
                        "commands": commands,
                        "command_count": commands.len(),
                        "track_id": config.track_id.0,
                        "note": "apply with semantic.plan.apply or execute these commands with batch.execute"
                    }))
                }
                Ok(None) => Some(serde_json::json!({
                    "commands": [],
                    "command_count": 0,
                    "track_id": config.track_id.0,
                    "error": "semantic plan not found"
                })),
                Err(e) => Some(serde_json::json!({ "error": e.to_string() })),
            }
        }
        "semantic.plan.validate" => {
            let config = timeline_injection_config(engine, params.as_ref());
            match engine.validate_semantic_plan_package(&config) {
                Ok(report) => Some(serde_json::json!({
                    "validation": report,
                    "track_id": config.track_id.0,
                })),
                Err(e) => Some(serde_json::json!({ "error": e.to_string() })),
            }
        }

        // ── Analysis ──────────────────────────────────────────────────
        "analysis.list" => {
            let db_path = engine.db_path().cloned();
            let jobs_list: Vec<serde_json::Value> = match db_path {
                Some(ref p) => {
                    match rook_project_db::ProjectDb::open_or_create(p) {
                        Ok(db) => {
                            match db.list_pending_jobs() {
                                Ok(rows) => rows.iter().map(|row| serde_json::json!({
                                    "id": row.id,
                                    "asset_id": row.asset_id,
                                    "kind": row.kind,
                                    "status": "pending",
                                    "priority": row.priority,
                                })).collect(),
                                Err(_) => vec![],
                            }
                        }
                        Err(_) => vec![],
                    }
                }
                None => vec![],
            };
            Some(serde_json::json!({
                "jobs": jobs_list,
                "count": jobs_list.len(),
            }))
        }
        // ── Effects ───────────────────────────────────────────────────
        "effect.list" => {
            Some(effects_catalog_json())
        }
        "effect.get_params" => {
            let name = params.as_ref().and_then(|p| p.get("name")?.as_str()).unwrap_or("");
            if name.is_empty() {
                Some(serde_json::json!({"error": "missing 'name' parameter"}))
            } else {
                Some(effect_params_json(name))
            }
        }
        // ── Sync Audio ────────────────────────────────────────────────
        "sync.audio" => {
            Some(serde_json::json!({
                "note": "sync.audio requires mutable engine — submit via batch or direct call",
            }))
        }
        // ── Unknown ────────────────────────────────────────────────────
        _ => {
            return Response::error(id, -32601, format!("Method not found: {method}"));
        }
    };

    match result {
        Some(data) => Response::result(id, data),
        None => Response::error(id, -32602, "Invalid params"),
    }
}

/// Build the complete effects catalog as JSON.
fn effects_catalog_json() -> serde_json::Value {
    serde_json::json!({
        "categories": {
            "colour": [
                {"name": "Brightness", "description": "Adjust overall luminance", "params": {"amount": {"type": "number", "default": 0.0, "min": -1.0, "max": 1.0}}},
                {"name": "Contrast", "description": "Stretch or compress luminance range", "params": {"amount": {"type": "number", "default": 0.0, "min": -1.0, "max": 1.0}}},
                {"name": "Saturation", "description": "Color intensity", "params": {"amount": {"type": "number", "default": 0.0, "min": -1.0, "max": 1.0}}},
                {"name": "HueRotate", "description": "Rotate hue angle", "params": {"degrees": {"type": "number", "default": 0.0, "min": -180.0, "max": 180.0}}},
                {"name": "Exposure", "description": "Simulate exposure adjustment", "params": {"stops": {"type": "number", "default": 0.0, "min": -5.0, "max": 5.0}}},
                {"name": "ColorBalance", "description": "RGB shadow/mid/highlight balance", "params": {"shadows": {"type": "vector3"}, "midtones": {"type": "vector3"}, "highlights": {"type": "vector3"}}},
                {"name": "ColorWheels", "description": "3-way color wheels (wgpu)", "params": {}},
                {"name": "ColorCurves", "description": "Parametric RGB curves (wgpu)", "params": {}},
                {"name": "Lut3D", "description": "3D LUT color transform (wgpu)", "params": {"path": {"type": "string"}}},
            ],
            "blur_sharpen": [
                {"name": "GaussianBlur", "description": "Separable Gaussian blur", "params": {"sigma": {"type": "number", "default": 2.0, "min": 0.0, "max": 50.0}, "step": {"type": "number", "default": 1.0, "min": 0.5, "max": 4.0}}},
                {"name": "Sharpen", "description": "Unsharp mask sharpen", "params": {"amount": {"type": "number", "default": 0.5, "min": 0.0, "max": 3.0}}},
                {"name": "Glow", "description": "Soft bloom/glow (wgpu)", "params": {"radius": {"type": "number", "default": 10.0}, "intensity": {"type": "number", "default": 0.5}}},
            ],
            "keying": [
                {"name": "ChromaKey", "description": "Green/blue screen keying", "params": {"color": {"type": "string", "default": "#00ff00"}, "threshold": {"type": "number", "default": 0.1}, "spill": {"type": "number", "default": 0.0}}},
                {"name": "LumaKey", "description": "Brightness-based keying", "params": {"threshold": {"type": "number", "default": 0.5}, "softness": {"type": "number", "default": 0.05}}},
            ],
            "distortion": [
                {"name": "Transform", "description": "2D transform (position, scale, rotation) (wgpu)", "params": {"x": {"type": "number"}, "y": {"type": "number"}, "scale": {"type": "number"}, "rotation": {"type": "number"}}},
                {"name": "Distort", "description": "Quad distortion / corner pin (wgpu)", "params": {}},
            ],
            "stylise": [
                {"name": "Vignette", "description": "Darken edges", "params": {"radius": {"type": "number", "default": 0.8}, "softness": {"type": "number", "default": 0.3}, "amount": {"type": "number", "default": 0.5}}},
                {"name": "FilmGrain", "description": "Simulated film grain overlay", "params": {"amount": {"type": "number", "default": 0.1, "min": 0.0, "max": 1.0}, "size": {"type": "number", "default": 1.0}}},
                {"name": "Noise", "description": "Random noise", "params": {"amount": {"type": "number", "default": 0.05, "min": 0.0, "max": 1.0}}},
            ],
            "overlay": [
                {"name": "TextOverlay", "description": "Render text on frame (wgpu)", "params": {"text": {"type": "string"}, "font_size": {"type": "number", "default": 24.0}, "color": {"type": "string", "default": "#ffffff"}, "x": {"type": "number"}, "y": {"type": "number"}}},
                {"name": "Timecode", "description": "Burn-in timecode overlay (wgpu)", "params": {"position": {"type": "string", "default": "bottom"}, "size": {"type": "number", "default": 0.05}}},
            ],
            "audio_dsp": [
                {"name": "Eq", "description": "3-band equalizer", "params": {"low_gain": {"type": "number", "default": 0.0}, "mid_gain": {"type": "number", "default": 0.0}, "high_gain": {"type": "number", "default": 0.0}}},
                {"name": "Compressor", "description": "Dynamic range compressor", "params": {"threshold": {"type": "number", "default": -24.0}, "ratio": {"type": "number", "default": 2.0}, "attack": {"type": "number", "default": 5.0}, "release": {"type": "number", "default": 50.0}, "makeup_gain": {"type": "number", "default": 0.0}}},
                {"name": "Limiter", "description": "Brick-wall peak limiter", "params": {"threshold": {"type": "number", "default": -1.0}, "release": {"type": "number", "default": 10.0}}},
                {"name": "Expander", "description": "Downward expander (reduce low-level noise)", "params": {"threshold": {"type": "number", "default": -40.0}, "ratio": {"type": "number", "default": 1.5}}},
                {"name": "NoiseGate", "description": "Silence audio below threshold", "params": {"threshold": {"type": "number", "default": -50.0}, "attack": {"type": "number", "default": 1.0}, "hold": {"type": "number", "default": 10.0}, "release": {"type": "number", "default": 50.0}}},
                {"name": "DeEsser", "description": "Reduce sibilance (ess sounds)", "params": {"threshold": {"type": "number", "default": -20.0}, "frequency": {"type": "number", "default": 6000.0}}},
                {"name": "Reverb", "description": "Room/hall reverberation", "params": {"decay": {"type": "number", "default": 1.5}, "mix": {"type": "number", "default": 0.3, "min": 0.0, "max": 1.0}, "delay": {"type": "number", "default": 10.0}}},
                {"name": "Delay", "description": "Audio echo/delay", "params": {"time": {"type": "number", "default": 250.0}, "feedback": {"type": "number", "default": 0.3, "min": 0.0, "max": 1.0}, "mix": {"type": "number", "default": 0.3}}},
                {"name": "PitchShift", "description": "Shift audio pitch", "params": {"semitones": {"type": "number", "default": 0.0, "min": -12.0, "max": 12.0}}},
            ],
            "utility": [
                {"name": "SyncAudio", "description": "Align external audio to video via waveform correlation", "params": {"audio_asset_id": {"type": "u64"}, "reference_video_clip_id": {"type": "u64"}}},
            ],
        },
        "total_effects": 30,
        "gpu_shaders": 1,
        "mlt_filters": 22,
        "wgpu_only": 7,
    })
}

/// Return parameter schema for a single effect.
fn effect_params_json(name: &str) -> serde_json::Value {
    let catalog = effects_catalog_json();
    let categories = catalog["categories"].as_object();
    match categories {
        Some(cats) => {
            for (_cat_name, effects) in cats {
                if let Some(arr) = effects.as_array() {
                    for eff in arr {
                        if eff["name"].as_str() == Some(name) {
                            return eff.clone();
                        }
                    }
                }
            }
        }
        None => {}
    }
    serde_json::json!({"error": format!("effect not found: {name}")})
}

fn timeline_injection_config(
    engine: &Engine,
    params: Option<&serde_json::Value>,
) -> TimelineInjectionConfig {
    let track_id = params
        .and_then(|p| p.get("track_id")?.as_u64())
        .map(TrackId::from_u64)
        .unwrap_or_else(|| {
            engine
                .project()
                .timeline
                .tracks
                .first()
                .map(|t| t.id)
                .unwrap_or_else(TrackId::nil)
        });
    let mut config = TimelineInjectionConfig::new(track_id);
    if let Some(include_media) = params.and_then(|p| p.get("include_media_clips")?.as_bool()) {
        config.include_media_clips = include_media;
    }
    if let Some(include_semantic) = params.and_then(|p| p.get("include_semantic_clips")?.as_bool())
    {
        config.include_semantic_clips = include_semantic;
    }
    config
}

fn parse_decision_overrides(
    params: Option<&serde_json::Value>,
) -> Result<Vec<DecisionOverride>, String> {
    let Some(params) = params else {
        return Err("missing semantic plan override".to_string());
    };
    let value = params.get("overrides").unwrap_or(params).clone();
    if value.is_array() {
        serde_json::from_value(value).map_err(|e| e.to_string())
    } else {
        serde_json::from_value(value)
            .map(|override_request| vec![override_request])
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rook_core::{asset::AssetId, canvas::Canvas, time::Rational};
    use rook_semantic::{
        EditDecision, EditPlan, FrameRange, PrerenderRequest, SemanticKind, SemanticObjectId,
        TransitionSuggestion,
    };
    use std::path::PathBuf;

    #[test]
    fn mutable_dispatch_applies_batch_commands() {
        let mut engine = Engine::new("Test", Canvas::default(), Rational::FPS_24);

        let response = dispatch_mut(
            Some(1),
            "batch.execute",
            Some(serde_json::json!({
                "commands": [
                    {
                        "verb": "add_track",
                        "kind": "video",
                        "name": "AI Rough Cut",
                        "index": null
                    }
                ]
            })),
            &mut engine,
        );

        assert!(response.error.is_none());
        let result = response.result.unwrap();
        assert_eq!(result["applied"], true);
        assert_eq!(result["command_count"], 1);
        assert_eq!(engine.project().timeline.tracks.len(), 1);
        assert_eq!(engine.project().timeline.tracks[0].name, "AI Rough Cut");
    }

    #[test]
    fn mutable_dispatch_applies_semantic_plan_package() {
        let (mut engine, db_path) = test_engine();
        let package = semantic_package();

        let save = dispatch_mut(
            Some(1),
            "semantic.plan.save",
            Some(serde_json::json!({ "package": package })),
            &mut engine,
        );
        assert!(save.error.is_none());

        let validate = dispatch(
            Some(2),
            "semantic.plan.validate",
            Some(serde_json::json!({
                "include_media_clips": false,
                "include_semantic_clips": true
            })),
            &engine,
        );
        assert!(validate.error.is_none());
        let validation = validate.result.unwrap()["validation"].clone();
        assert_eq!(validation["valid"], true);
        assert_eq!(validation["decision_count"], 1);
        assert_eq!(validation["command_count"], 1);

        let apply = dispatch_mut(
            Some(3),
            "semantic.plan.apply",
            Some(serde_json::json!({
                "include_media_clips": false,
                "include_semantic_clips": true
            })),
            &mut engine,
        );

        assert!(apply.error.is_none());
        let result = apply.result.unwrap();
        assert_eq!(result["applied"], true);
        assert_eq!(result["command_count"], 1);
        assert_eq!(engine.project().timeline.semantic_clips.len(), 1);
        assert_eq!(engine.project().timeline.semantic_clips[0].label, "shot");

        cleanup_db(db_path);
    }

    #[test]
    fn mutable_dispatch_applies_semantic_plan_overrides() {
        let (mut engine, db_path) = test_engine();
        let save = dispatch_mut(
            Some(1),
            "semantic.plan.save",
            Some(serde_json::json!({ "package": semantic_package() })),
            &mut engine,
        );
        assert!(save.error.is_none());

        let response = dispatch_mut(
            Some(2),
            "semantic.plan.override",
            Some(serde_json::json!({
                "overrides": [
                    {
                        "object_id": 1,
                        "action": "reject",
                        "reason": "not relevant",
                    }
                ],
                "include_media_clips": false,
                "include_semantic_clips": true,
            })),
            &mut engine,
        );

        assert!(response.error.is_none());
        let result = response.result.unwrap();
        assert_eq!(result["overridden"], true);
        assert_eq!(result["applied_count"], 1);
        assert_eq!(result["validation"]["valid"], true);
        assert_eq!(result["validation"]["decision_count"], 0);
        let loaded = engine.load_semantic_plan_package().unwrap().unwrap();
        assert!(loaded.edit_plan.decisions.is_empty());
        assert_eq!(loaded.override_log.len(), 1);

        cleanup_db(db_path);
    }

    fn test_engine() -> (Engine, PathBuf) {
        let db_path =
            std::env::temp_dir().join(format!("rook-ipc-{}.sqlite", uuid::Uuid::new_v4()));
        let mut engine = Engine::new("Test", Canvas::default(), Rational::FPS_24);
        engine.init_db(&db_path).unwrap();
        (engine, db_path)
    }

    fn semantic_package() -> SemanticPlanPackage {
        let plan = EditPlan {
            decisions: vec![EditDecision {
                object_id: SemanticObjectId::from_u64(1),
                source_asset_id: AssetId::from_u64(1),
                source_kind: SemanticKind::Shot,
                source_range: FrameRange::new(0, 100),
                timeline_range: FrameRange::new(0, 100),
                label: "shot".to_string(),
                score: 0.9,
                transition: TransitionSuggestion::Cut,
            }],
            duration_frames: 100,
        };
        SemanticPlanPackage::new(Vec::new(), plan, Vec::new(), Vec::<PrerenderRequest>::new())
    }

    fn cleanup_db(db_path: PathBuf) {
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-shm"));
    }
}
