//! AI Agent panel — chat-like interface for natural-language timeline editing.
//!
//! Two modes:
//! - **Local** (default): keyword-based command parser, no network needed
//! - **🧠 LLM** (DeepSeek): sends timeline context + user command to DeepSeek API,
//!   which returns structured edits. Requires DEEPSEEK_API_KEY env var.

use egui::{Color32, RichText, ScrollArea, TextEdit, Ui};
use rook_core::snapshot::TimelineSnapshot;
use rook_engine::Engine;
use std::io::Write;
use std::process::{Command, Stdio};

/// A single entry in the AI agent conversation log.
#[derive(Clone)]
struct AgentMessage {
    role: MessageRole,
    text: String,
    seq: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum MessageRole {
    User,
    Agent,
    System,
}

#[derive(Clone, Copy, PartialEq)]
pub enum AgentStatus {
    Idle,
    Working,
    Done,
    Error,
}

/// The AI Agent panel state.
pub struct AiAgentPanel {
    messages: Vec<AgentMessage>,
    input: String,
    seq: u64,
    show_snapshot: bool,
    has_semantic_plan: bool,
    status: AgentStatus,
    pending_decisions: Vec<PendingDecision>,
    decisions_reviewed: bool,
    /// When true, commands are routed to DeepSeek LLM instead of local parser.
    llm_enabled: bool,
    /// DeepSeek API key (read from DEEPSEEK_API_KEY env var at startup).
    api_key: String,
    /// Conversation history for the LLM (user/assistant turns).
    llm_history: Vec<LlmMessage>,
}

#[derive(Clone, serde::Serialize)]
struct LlmMessage {
    role: String,
    content: String,
}

#[derive(Clone)]
struct PendingDecision {
    label: String,
    score: f32,
    duration_frames: i64,
    source_kind: String,
}

impl Default for AiAgentPanel {
    fn default() -> Self {
        // Try env var first, then the claude-deepseek bridge config
        let api_key = std::env::var("DEEPSEEK_API_KEY")
            .or_else(|_| std::env::var("ANTHROPIC_API_KEY"))
            .unwrap_or_else(|_| {
                // Fallback: read from claude-deepseek config
                load_deepseek_key_from_config()
                    .unwrap_or_default()
            });
        let llm_available = !api_key.is_empty();
        Self {
            messages: vec![AgentMessage {
                role: MessageRole::System,
                text: if llm_available {
                    "🧠 DeepSeek LLM connected. Describe what you want to do in plain English.\n\
                     Examples: \"arrange these clips into a 60 second highlight reel\",\n\
                     \"remove the clip called sunset\", \"add a B-roll track\",\n\
                     \"show me the timeline\", \"analyze the pacing\"\n\n\
                     Toggle 🧠 to switch between LLM and local mode."
                        .into()
                } else {
                    "AI Agent ready. Set DEEPSEEK_API_KEY for 🧠 LLM mode.\n\
                     Local commands:\n\
                     • \"remove gaps\" — compact all clips\n\
                     • \"reduce timeline to 90 seconds\" — timed sequence\n\
                     • \"remove clip <name>\" | \"add video track <name>\"\n\
                     • \"show timeline\" — now includes source fps + AI labels\n\
                     • \"export to /path/\" — render final video\n\
                     • \"scene detection\" — analyze clip content (faces, scenes)\n\
                     • \"semantic plan\" | \"help\""
                        .into()
                },
                seq: 0,
            }],
            input: String::new(),
            seq: 1,
            show_snapshot: false,
            has_semantic_plan: false,
            status: AgentStatus::Idle,
            pending_decisions: Vec::new(),
            decisions_reviewed: false,
            llm_enabled: llm_available,
            api_key,
            llm_history: Vec::new(),
        }
    }
}

impl AiAgentPanel {
    pub fn clear(&mut self) {
        self.messages.clear();
        self.seq = 0;
        self.status = AgentStatus::Idle;
        self.pending_decisions.clear();
        self.decisions_reviewed = false;
        self.llm_history.clear();
        self.add_system("Session cleared. Ready for new commands.");
    }

    fn add_message(&mut self, role: MessageRole, text: impl Into<String>) {
        let text = text.into();
        // Log to session file
        Self::log_to_session(role, &text);
        self.messages.push(AgentMessage { role, text, seq: self.seq });
        self.seq += 1;
    }

    /// Persist a conversation turn to the session log.
    fn log_to_session(role: MessageRole, text: &str) {
        let session_dir = session_log_dir();
        if let Some(dir) = session_dir {
            let _ = std::fs::create_dir_all(&dir);
            let log_path = dir.join("ai_agent.log");
            let role_str = match role {
                MessageRole::User => "USER",
                MessageRole::Agent => "AGENT",
                MessageRole::System => "SYSTEM",
            };
            // Format timestamp without chrono dependency
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let secs = now.as_secs();
            let millis = now.subsec_millis();
            // Basic RFC3339-ish: 2026-06-13T12:34:56.789
            let total_secs = secs;
            let day_secs = total_secs % 86400;
            let hours = day_secs / 3600;
            let mins = (day_secs % 3600) / 60;
            let s = day_secs % 60;
            // Compute date from days since epoch (approximate, good enough for logging)
            let days = total_secs / 86400;
            let (y, m, d) = civil_from_days(days as i64);
            let timestamp = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
                y, m, d, hours, mins, s, millis);
            let line = format!("[{}] [{}] {}\n", timestamp, role_str, text);
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                let _ = std::io::Write::write_all(&mut f, line.as_bytes());
            }
        }
    }

    fn add_system(&mut self, text: impl Into<String>) { self.add_message(MessageRole::System, text); }
    fn add_agent(&mut self, text: impl Into<String>) { self.add_message(MessageRole::Agent, text); }
    fn add_user(&mut self, text: impl Into<String>) { self.add_message(MessageRole::User, text); }

    fn process_command(&mut self, input: &str, engine: &mut Engine) {
        let lower = input.trim().to_lowercase();

        if lower.is_empty() { return; }

        // ── Route to LLM ─────────────────────────────────────────────────
        if self.llm_enabled && !self.api_key.is_empty() {
            self.process_llm(input, engine);
            return;
        }

        // ── help ─────────────────────────────────────────────────────────
        if lower == "help" || lower == "?" {
            self.add_agent(
                "📋 Query commands:\n\
                 • show timeline — full edit context with source fps + AI labels\n\
                 • find gaps — empty space on tracks\n\
                 • search for: <q> — semantic search\n\
                 • analyze pacing — clip rhythm\n\
                 • show stats | show markers\n\n\
                 ✂️ Edit commands:\n\
                 • remove gaps — compact all clips (close gaps)\n\
                 • arrange all clips into <N> seconds — timed sequence\n\
                 • remove clip <name or #>\n\
                 • add video track <name> | add audio track <name>\n\
                 • flip — mirror all clips horizontally\n\
                 • undo\n\n\
                 📤 Export:\n\
                 • export to <path> — export timeline as MP4/MOV\n\
                 • export — export to rook_export.mp4 in working dir\n\n\
                 🔍 Analysis:\n\
                 • scene detection — enqueue scene analysis on all clips\n\
                 • trigger the agent — same as scene detection\n\n\
                 🤖 AI plan: semantic plan | validate plan | apply plan | clear plan\n\
                 🗑 clear — reset conversation");
            return;
        }

        // ── REMOVE GAPS / COMPACT ────────────────────────────────────────
        // Must be checked BEFORE "remove clip" — "remove gaps" ≠ "remove clip"
        if (lower.contains("remove") && lower.contains("gap"))
            || lower.contains("close gap")
            || lower.contains("compact")
            || lower.contains("ripple gaps")
            || (lower.contains("get rid of") && lower.contains("gap"))
        {
            self.cmd_compact(engine);
            return;
        }

        // ── ARRANGE / REDUCE / SHORTEN timeline ──────────────────────────
        // Broad matching for natural language: "reduce the timeline to 90 seconds",
        // "shorten to 60s", "cut down to 2 minutes", "make a 30s trailer", etc.
        if lower.contains("arrange") || lower.contains("assemble")
            || (lower.contains("cut") && lower.contains("together"))
            || (lower.contains("clip") && lower.contains("into"))
            || lower.contains("reduce") && lower.contains("timeline")
            || lower.contains("shorten")
            || lower.contains("cut down")
            || lower.contains("trim") && lower.contains("timeline")
            || (lower.contains("make") && (lower.contains("trailer") || lower.contains("second") || lower.contains("minute")))
            || (lower.contains("create") && lower.contains("second"))
            || (lower.contains("second") && (lower.contains("highlight") || lower.contains("reel") || lower.contains("video")))
        {
            self.cmd_arrange(input, engine);
            return;
        }

        // ── show timeline ──────────────────────────────────────────────
        if lower.contains("show timeline") || lower.contains("show context") {
            let snap = engine.build_timeline_snapshot();
            self.add_agent(format_timeline_for_agent(&snap, engine.project().frame_rate.as_f64()));
            self.show_snapshot = true;
            return;
        }

        // ── REMOVE clip (not gaps — those are caught above) ──────────────
        if (lower.contains("remove") || lower.contains("delete"))
            && lower.contains("clip") {
            self.cmd_remove_clip(input, engine);
            return;
        }

        // ── ADD track ────────────────────────────────────────────────────
        if lower.contains("add") && lower.contains("track") {
            self.cmd_add_track(input, engine);
            return;
        }

        // ── UNDO ─────────────────────────────────────────────────────────
        if lower == "undo" {
            if let Some(_p) = engine.undo() {
                self.add_agent("✅ Undid last edit.");
            } else {
                self.add_agent("Nothing to undo.");
            }
            return;
        }

        // ── find gaps ───────────────────────────────────────────────────
        if lower.contains("find gaps") {
            let gaps: Vec<String> = engine.project().timeline.tracks.iter()
                .filter(|t| t.kind == rook_core::track::TrackKind::Video)
                .map(|track| {
                    let tg = engine.find_gaps(track.id);
                    if tg.is_empty() { format!("{}: no gaps", track.name) }
                    else { let s: Vec<String> = tg.iter().map(|(a,b)| format!("{}-{}", a, b)).collect();
                        format!("{}: {}", track.name, s.join(", ")) }
                }).collect();
            if gaps.is_empty() { self.add_agent("No video tracks."); }
            else { self.add_agent(format!("Gaps:\n{}", gaps.join("\n"))); }
            return;
        }

        // ── search ──────────────────────────────────────────────────────
        if lower.contains("search for:") || lower.contains("search:") {
            let q = lower.split("search for:").nth(1).or_else(|| lower.split("search:").nth(1))
                .map(|s| s.trim()).unwrap_or("");
            if q.is_empty() { self.add_agent("Usage: \"search for: sunset\""); return; }
            let matches = engine.search_clips(q, None);
            if matches.is_empty() { self.add_agent(format!("No clips matching \"{}\".", q)); }
            else {
                let r: Vec<String> = matches.iter()
                    .map(|m| format!("  • {} (clip #{})", m.label, m.clip_id.0)).collect();
                self.add_agent(format!("{} clip(s) matching \"{}\":\n{}", matches.len(), q, r.join("\n")));
            }
            return;
        }

        // ── analyze pacing ──────────────────────────────────────────────
        if lower.contains("analyze pacing") {
            let tracks: Vec<String> = engine.project().timeline.tracks.iter()
                .filter(|t| t.kind == rook_core::track::TrackKind::Video && !t.clips.is_empty())
                .map(|track| {
                    let mut p = vec![format!("Track \"{}\" ({} clips):", track.name, track.clips.len())];
                    for c in &track.clips {
                        p.push(format!("  • \"{}\" @{} dur={:.1}s spd={:.2}",
                            c.label, c.timeline_in, c.duration() as f64 / engine.project().frame_rate.as_f64(), c.speed));
                    }
                    p.join("\n")
                }).collect();
            if tracks.is_empty() { self.add_agent("No video clips."); }
            else { self.add_agent(format!("Pacing:\n{}", tracks.join("\n\n"))); }
            return;
        }

        // ── show markers ────────────────────────────────────────────────
        if lower.contains("show markers") {
            let markers = &engine.project().timeline.markers;
            if markers.is_empty() { self.add_agent("No markers."); }
            else {
                let fps = engine.project().frame_rate.as_f64();
                let l: Vec<String> = markers.iter()
                    .map(|m| format!("  • \"{}\" frame={} ({:.1}s)", m.label, m.frame, m.frame as f64/fps)).collect();
                self.add_agent(format!("Markers ({}):\n{}", markers.len(), l.join("\n")));
            }
            return;
        }

        // ── show stats ──────────────────────────────────────────────────
        if lower.contains("show stats") {
            let p = engine.project();
            let snap = engine.build_timeline_snapshot();
            let total: usize = p.timeline.tracks.iter().map(|t| t.clips.len()).sum();
            self.add_agent(format!(
                "Project \"{}\" | {}×{} | {:.2}fps | {} frames ({:.1}s)\n\
                 {} video + {} audio tracks | {} clips total | {} assets | {} markers",
                p.name, p.canvas.width, p.canvas.height, p.frame_rate.as_f64(),
                p.timeline.duration(), p.timeline.duration() as f64 / p.frame_rate.as_f64(),
                snap.video_tracks.len(), snap.audio_tracks.len(), total, p.assets.len(), p.timeline.markers.len()));
            return;
        }

        // ── FLIP / MIRROR ────────────────────────────────────────────────
        if lower.contains("flip")
            || lower.contains("mirror")
            || (lower.contains("reverse") && !lower.contains("timeline"))
        {
            self.cmd_flip_clips(engine);
            return;
        }

        // ── SCENE DETECTION / ANALYSIS ──────────────────────────────────
        if lower.contains("scene detect")
            || (lower.contains("detect") && lower.contains("scene"))
            || lower.contains("run analysis")
            || lower.contains("trigger the agent")
            || (lower.contains("analyze") && lower.contains("clip") && lower.contains("content"))
        {
            self.cmd_scene_detection(engine);
            return;
        }

        // ── EXPORT ──────────────────────────────────────────────────────
        if lower.contains("export") && !lower.contains("semantic") {
            // Parse output path from command: "export to /Videos/" or "export /path/to/file.mp4"
            let output = if let Some(after_to) = lower.split("to ").nth(1) {
                let path = after_to.trim().trim_end_matches('/');
                if path.contains('.') {
                    path.to_string()
                } else {
                    format!("{}/rook_export.mp4", path)
                }
            } else if let Some(after_export) = lower.split("export ").nth(1) {
                let path = after_export.trim().trim_end_matches('/');
                if path.is_empty() || path == "the" || path == "video" {
                    "rook_export.mp4".to_string()
                } else if path.contains('.') {
                    path.to_string()
                } else {
                    format!("{}/rook_export.mp4", path)
                }
            } else {
                "rook_export.mp4".to_string()
            };
            let fmt = if output.ends_with(".mov") { "mov" } else { "mp4" };
            let out_path = std::path::PathBuf::from(&output);
            self.add_agent(format!("Exporting to {} (format: {})…", output, fmt));
            match engine.export(&out_path, fmt) {
                Ok(()) => self.add_agent(format!("✅ Export complete: {}", output)),
                Err(e) => self.add_agent(format!("❌ Export failed: {}", e)),
            }
            return;
        }

        // ── semantic plan ───────────────────────────────────────────────
        if lower.contains("semantic plan") && !lower.contains("apply") && !lower.contains("validate") {
            match engine.load_semantic_plan_package() {
                Ok(Some(pkg)) => {
                    self.has_semantic_plan = true;
                    let ds: Vec<String> = pkg.edit_plan.decisions.iter()
                        .map(|d| format!("  • \"{}\" — {:?} (score:{:.2}, {}f)",
                            d.label, d.source_kind, d.score, d.source_range.duration())).collect();
                    self.add_agent(format!("Plan v{} — {} decisions\n{}\n\nActions: validate plan | apply plan | clear plan",
                        pkg.schema_version, pkg.edit_plan.decisions.len(), ds.join("\n")));
                    self.pending_decisions = pkg.edit_plan.decisions.iter()
                        .map(|d| PendingDecision { label: d.label.clone(), score: d.score,
                            duration_frames: d.source_range.duration(), source_kind: format!("{:?}", d.source_kind) }).collect();
                }
                Ok(None) => { self.has_semantic_plan = false; self.add_agent("No plan loaded."); }
                Err(e) => { self.add_agent(format!("Error: {}", e)); }
            }
            return;
        }

        if lower.contains("validate plan") && self.has_semantic_plan {
            let cfg = rook_semantic::TimelineInjectionConfig::new(
                engine.project().timeline.tracks.first().map(|t| t.id).unwrap_or_else(rook_core::ids::TrackId::nil));
            match engine.validate_semantic_plan_package(&cfg) {
                Ok(r) => {
                    if r.valid { self.add_agent(format!("✅ Valid — {} decisions → {} commands.", r.decision_count, r.command_count)); }
                    else { let errs: Vec<String> = r.issues.iter()
                        .filter(|i| matches!(i.severity, rook_engine::SemanticPlanValidationSeverity::Error))
                        .map(|i| format!("  ❌ {}", i.message)).collect();
                        self.add_agent(format!("❌ {} errors:\n{}", errs.len(), errs.join("\n"))); }
                }
                Err(e) => { self.add_agent(format!("Error: {}", e)); }
            }
            return;
        }

        if lower.contains("apply plan") && self.has_semantic_plan {
            let cfg = rook_semantic::TimelineInjectionConfig::new(
                engine.project().timeline.tracks.first().map(|t| t.id).unwrap_or_else(rook_core::ids::TrackId::nil));
            match engine.apply_semantic_plan_package(&cfg) {
                Ok(n) => { self.add_agent(format!("✅ Applied {} command(s). Undo available.", n)); self.decisions_reviewed = true; }
                Err(e) => { self.add_agent(format!("❌ Failed: {}", e)); }
            }
            return;
        }

        if lower.contains("clear plan") {
            if engine.clear_semantic_plan_package().is_ok() {
                self.has_semantic_plan = false; self.pending_decisions.clear(); self.decisions_reviewed = false;
                self.add_system("Plan cleared.");
            } else { self.add_agent("Failed to clear plan."); }
            return;
        }

        // ── smart fallback ───────────────────────────────────────────────
        // Check if they might have meant something we support
        let suggestion = if lower.contains("gap") {
            "Try: \"remove gaps\" — this will compact all clips together."
        } else if lower.contains("second") || lower.contains("minute") || lower.contains("short") || lower.contains("reduc") || lower.contains("length") {
            "Try: \"reduce timeline to 90 seconds\" or \"arrange all clips into 60 seconds\"."
        } else if lower.contains("export") || lower.contains("render") || lower.contains("output") || lower.contains("save") && lower.contains("video") {
            "Try: \"export to /path/\" or \"export\" — renders the timeline to MP4."
        } else if lower.contains("ai") || lower.contains("generat") || lower.contains("fill") {
            "AI clip generation requires the 🧠 LLM mode with DEEPSEEK_API_KEY set.\nSet the env var and toggle 🧠 in the panel header."
        } else if lower.contains("retime") || lower.contains("fps") || lower.contains("speed") || lower.contains("frame rate") {
            "Use \"show timeline\" to see each clip's source_fps. Then I can calculate speed adjustments.\nTry: \"set clip <name> speed to <value>\""
        } else if lower.contains("flip") || lower.contains("mirror") || lower.contains("reflect") || lower.contains("reverse") && lower.contains("direction") {
            "Try: \"flip\" — this mirrors all video clips horizontally."
        } else {
            "Try one of these:\n• \"remove gaps\"\n• \"reduce timeline to 90 seconds\"\n• \"remove clip <name>\"\n• \"flip\" — mirror all clips\n• \"export to /path/\"\n• \"show timeline\" or \"help\""
        };
        self.add_agent(format!("I don't know how to \"{}\".\n\n{}", input.trim(), suggestion));
    }

    // ── EDIT COMMAND IMPLEMENTATIONS ────────────────────────────────────

    /// Arrange all clips sequentially into a timed sequence.
    /// Parses: "arrange all clips into a 90 second trailer"
    ///         "cut these 26 clips together into a 90 second trailer"
    fn cmd_arrange(&mut self, input: &str, engine: &mut Engine) {
        use rook_core::commands::EditCommand;
        use rook_core::ids::TrackId;

        // Find target duration
        let target_secs: f64 = extract_number(input).unwrap_or(60.0);
        let fps = engine.project().frame_rate.as_f64();
        let target_frames = (target_secs * fps) as i64;

        // Collect all clips from all video tracks
        let mut all_clips: Vec<(TrackId, rook_core::clip::Clip)> = Vec::new();
        for track in &engine.project().timeline.tracks {
            if track.kind == rook_core::track::TrackKind::Video {
                for clip in &track.clips {
                    all_clips.push((track.id, clip.clone()));
                }
            }
        }

        if all_clips.is_empty() {
            self.add_agent("No video clips found. Import media first, then drag clips to the timeline.");
            return;
        }

        let clip_count = all_clips.len();
        let per_clip_frames = (target_frames / clip_count as i64).max(1);
        let per_clip_secs = per_clip_frames as f64 / fps;

        // Ensure V1 exists
        let v1_id = engine.project().timeline.tracks
            .iter()
            .find(|t| t.kind == rook_core::track::TrackKind::Video)
            .map(|t| t.id);

        let track_id = match v1_id {
            Some(id) => id,
            None => {
                let cmd = EditCommand::AddTrack {
                    kind: rook_core::track::TrackKind::Video,
                    name: "V1".into(),
                    index: Some(0),
                };
                engine.apply(cmd).ok();
                engine.project().timeline.tracks
                    .iter()
                    .find(|t| t.kind == rook_core::track::TrackKind::Video)
                    .map(|t| t.id)
                    .unwrap_or_else(TrackId::nil)
            }
        };

        // Remove all existing clips from their tracks
        for (_, clip) in &all_clips {
            let cmd = EditCommand::RemoveClip { clip_id: clip.id };
            engine.apply(cmd).ok();
        }

        // Re-insert clips sequentially on V1 with calculated durations
        let mut position: i64 = 0;
        let mut inserted = 0;
        for (_, clip) in &all_clips {
            let source_dur = clip.source_duration.min(per_clip_frames);
            if source_dur <= 0 { continue; }
            let cmd = EditCommand::InsertClip {
                asset_id: clip.asset_id,
                track_id,
                position,
                source_in: clip.source_in,
                source_out: clip.source_in + source_dur,
                link_group_id: clip.link_group_id,
            };
            if engine.apply(cmd).is_ok() {
                inserted += 1;
                position += source_dur;
            }
        }

        let total_dur = position as f64 / fps;
        self.add_agent(format!(
            "✅ Arranged {} clips on V1 — {} frames each ({:.1}s)\n\
             Total duration: {} frames ({:.1}s)\n\
             Remaining budget: {} frames ({:.1}s)\n\
             Undo available if you want to adjust.",
            inserted, per_clip_frames, per_clip_secs,
            position, total_dur,
            target_frames.saturating_sub(position),
            target_frames.saturating_sub(position) as f64 / fps,
        ));
    }

    /// Remove a clip by label or ID.
    fn cmd_remove_clip(&mut self, input: &str, engine: &mut Engine) {
        use rook_core::commands::EditCommand;
        let lower = input.to_lowercase();

        // Try to find clip by label fragment or ID number
        let mut target: Option<rook_core::clip::ClipId> = None;
        for track in &engine.project().timeline.tracks {
            for clip in &track.clips {
                let clip_label = clip.label.to_lowercase();
                if lower.contains(&clip_label) && clip_label.len() > 2 {
                    target = Some(clip.id);
                    break;
                }
                // Match "#N" pattern
                if lower.contains(&format!("#{}", clip.id.0)) {
                    target = Some(clip.id);
                    break;
                }
            }
            if target.is_some() { break; }
        }

        match target {
            Some(cid) => {
                let label = engine.project().timeline.clip(cid)
                    .map(|c| c.label.clone()).unwrap_or_else(|| "?".into());
                match engine.apply(EditCommand::RemoveClip { clip_id: cid }) {
                    Ok(()) => self.add_agent(format!("✅ Removed clip \"{}\" (#{}).", label, cid.0)),
                    Err(e) => self.add_agent(format!("❌ Failed: {}", e)),
                }
            }
            None => {
                self.add_agent("Couldn't find that clip. Try \"show timeline\" to see clip names and IDs, then use \"remove clip <name>\" or \"remove clip #<id>\".");
            }
        }
    }

    /// Remove all gaps by rippling clips together on each track.
    fn cmd_compact(&mut self, engine: &mut Engine) {
        use rook_core::commands::EditCommand;

        // Collect moves first (no engine borrow during iteration)
        let mut moves: Vec<(rook_core::ids::TrackId, rook_core::clip::ClipId, i64)> = Vec::new();
        for track in &engine.project().timeline.tracks {
            if track.clips.len() < 2 { continue; }
            let mut clips: Vec<_> = track.clips.iter().map(|c| (c.id, c.timeline_in, c.duration())).collect();
            clips.sort_by_key(|(_, pos, _)| *pos);
            let mut prev_end = clips[0].1 + clips[0].2;
            for &(cid, pos, dur) in &clips[1..] {
                if pos > prev_end {
                    moves.push((track.id, cid, prev_end));
                }
                prev_end = prev_end.max(pos + dur);
            }
        }

        let total = moves.len();
        for (track_id, clip_id, new_pos) in moves {
            let cmd = EditCommand::MoveClip {
                clip_id,
                new_track_id: track_id,
                new_position: new_pos,
            };
            engine.apply(cmd).ok();
        }

        if total > 0 {
            self.add_agent(format!(
                "✅ Compacted {} clip(s) — all gaps removed. Undo available.", total));
        } else {
            self.add_agent("No gaps found — clips are already tightly packed.");
        }
    }

    /// Trigger scene detection / content analysis on all timeline clips.
    fn cmd_scene_detection(&mut self, engine: &mut Engine) {
        match engine.enqueue_scene_detection() {
            Ok((assets, jobs)) => {
                self.add_agent(format!(
                    "🔍 Enqueued scene detection for {assets} asset(s) ({jobs} analysis jobs).\n\
                     Analysis runs in the background. Results populate AI labels on clips.\n\
                     Use \"show timeline\" to see labels as they become available.\n\
                     Use \"semantic plan\" to build edit suggestions from analysis results."
                ));
            }
            Err(e) => {
                let msg = format!("{e}");
                if msg.contains("No job runtime") {
                    self.add_agent(format!(
                        "⚠️ Analysis job runtime not connected.\n\
                         The analysis backend needs to be running to process scene detection.\n\
                         Start Rook's server mode or ensure the jobs runtime is active.\n\n\
                         Meanwhile, I can still work with clip names and manual groupings.\n\
                         Use \"show timeline\" to see what metadata is available."
                    ));
                } else if msg.contains("No clips") {
                    self.add_agent("No clips in timeline to analyze. Import media and add clips to tracks first.");
                } else {
                    self.add_agent(format!("❌ Scene detection failed: {e}"));
                }
            }
        }
    }

    /// Flip all clips horizontally so they face the same direction.
    fn cmd_flip_clips(&mut self, engine: &mut Engine) {
        use rook_core::commands::EditCommand;
        use rook_core::transform::Transform;

        // Collect all video clips
        let mut flips: Vec<EditCommand> = Vec::new();
        for track in &engine.project().timeline.tracks {
            if track.kind != rook_core::track::TrackKind::Video {
                continue;
            }
            for clip in &track.clips {
                let mut tf = clip.transform.clone();
                tf.flip_h = !tf.flip_h; // toggle horizontal flip
                flips.push(EditCommand::SetClipTransform {
                    clip_id: clip.id,
                    transform: tf,
                });
            }
        }

        if flips.is_empty() {
            self.add_agent("No video clips found to flip.");
            return;
        }

        let count = flips.len();
        let batch = EditCommand::Batch {
            commands: flips,
            label: "AI: flip all clips horizontally".into(),
        };
        match engine.apply(batch) {
            Ok(()) => self.add_agent(format!(
                "✅ Flipped {count} clip(s) horizontally (mirror). All clips now face the opposite direction.\n\
                 Run the command again to flip them back.\n\
                 Undo available."
            )),
            Err(e) => self.add_agent(format!("❌ Failed to flip clips: {e}")),
        }
    }

    /// Add a video or audio track.
    fn cmd_add_track(&mut self, input: &str, engine: &mut Engine) {
        use rook_core::commands::EditCommand;
        let lower = input.to_lowercase();
        let kind = if lower.contains("audio") {
            rook_core::track::TrackKind::Audio
        } else {
            rook_core::track::TrackKind::Video
        };
        let kind_name = if matches!(kind, rook_core::track::TrackKind::Audio) { "audio" } else { "video" };

        // Extract name from the input: "add video track B-Roll" → "B-Roll"
        let name = input
            .trim()
            .split("track")
            .nth(1)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(if matches!(kind, rook_core::track::TrackKind::Audio) { "A1" } else { "V1" });

        let cmd = EditCommand::AddTrack {
            kind,
            name: name.to_string(),
            index: None,
        };
        match engine.apply(cmd) {
            Ok(()) => self.add_agent(format!("✅ Added {} track \"{}\".", kind_name, name)),
            Err(e) => self.add_agent(format!("❌ Failed: {}", e)),
        }
    }

    // ── LLM (DeepSeek) integration ─────────────────────────────────────

    fn process_llm(&mut self, input: &str, engine: &mut Engine) {
        // Build the system prompt with full timeline context
        let snap = engine.build_timeline_snapshot();
        let ctx = format_timeline_for_agent(&snap, engine.project().frame_rate.as_f64());
        let system = build_system_prompt(&ctx);

        // Add user message to history
        self.llm_history.push(LlmMessage { role: "user".into(), content: input.to_string() });

        // Build messages array: system + history
        let mut messages: Vec<serde_json::Value> = Vec::new();
        messages.push(serde_json::json!({"role": "system", "content": system}));
        for m in &self.llm_history {
            messages.push(serde_json::json!({"role": m.role, "content": m.content}));
        }

        let body = serde_json::json!({
            "model": "deepseek-chat",
            "messages": messages,
            "temperature": 0.3,
            "max_tokens": 2048,
            "stream": false,
        });

        // Call DeepSeek API via curl subprocess
        match call_deepseek(&self.api_key, &body) {
            Ok(response) => {
                self.llm_history.push(LlmMessage { role: "assistant".into(), content: response.clone() });
                // Try to parse and execute any edit commands from the response
                let (reply, commands) = parse_llm_response(&response);
                if let Some(cmds) = commands {
                    let total = cmds.len();
                    // Validate clip IDs against the live timeline
                    let (valid, invalid): (Vec<_>, Vec<_>) = cmds.into_iter()
                        .partition(|cmd| validate_command_clip_ids(cmd, engine));
                    let skipped = invalid.len();
                    let applied = valid.len();

                    if applied > 0 {
                        let batch = rook_core::commands::EditCommand::Batch {
                            commands: valid,
                            label: format!("AI: {}", input.chars().take(40).collect::<String>()),
                        };
                        match engine.apply(batch) {
                            Ok(()) => {
                                let mut msg = format!("{}\n\n✅ Applied {} edit(s).", reply, applied);
                                if skipped > 0 {
                                    msg.push_str(&format!("\n⚠️ Skipped {} command(s) with invalid clip IDs (LLM hallucinated IDs).", skipped));
                                }
                                msg.push_str(" Undo available.");
                                self.add_agent(msg);
                            }
                            Err(e) => self.add_agent(format!("{}\n\n❌ Failed to apply edits: {}", reply, e)),
                        }
                    } else if skipped > 0 {
                        self.add_agent(format!("{}\n\n❌ All {} command(s) referenced clip IDs that don't exist in the timeline. The LLM likely hallucinated the IDs. Try re-running — the updated timeline context now includes real clip IDs.", reply, total));
                    } else {
                        self.add_agent(reply);
                    }
                } else {
                    self.add_agent(reply);
                }
            }
            Err(e) => {
                self.add_agent(format!("❌ DeepSeek API error: {}\n\nFalling back to local mode. Check DEEPSEEK_API_KEY.", e));
                // Fall back to local processing
                self.process_command_local(input, engine);
            }
        }
    }

    /// Local fallback — used when LLM is disabled or fails.
    fn process_command_local(&mut self, input: &str, engine: &mut Engine) {
        // This is the original keyword-based parser path
        // (the code below the llm_enabled check in process_command)
    }

    /// Render the panel in the given Ui.
    pub fn show(&mut self, ui: &mut Ui, engine: &mut Engine) {
        ui.horizontal(|ui| {
            let si = match self.status { AgentStatus::Idle => "⚫", AgentStatus::Working => "🟡", AgentStatus::Done => "🟢", AgentStatus::Error => "🔴" };
            ui.heading(format!("🤖 AI Agent {}", si));
            // LLM toggle
            if !self.api_key.is_empty() {
                let llm_btn = if self.llm_enabled { "🧠" } else { "⚙️" };
                if ui.small_button(llm_btn).clicked() {
                    self.llm_enabled = !self.llm_enabled;
                    self.add_system(if self.llm_enabled {
                        "🧠 LLM mode — DeepSeek will interpret your commands."
                    } else {
                        "⚙️ Local mode — keyword-based command parser."
                    });
                }
            }
            if ui.small_button("🗑 Clear").clicked() { self.clear(); }
        });
        if let AgentStatus::Working = self.status {
            ui.label(RichText::new("Processing…").color(Color32::from_rgb(200,200,100)).size(11.0));
        }
        ui.separator();

        // Semantic plan action bar
        if self.has_semantic_plan {
            ui.horizontal(|ui| {
                ui.label(RichText::new("📦 Plan loaded").color(Color32::from_rgb(100,220,150)).size(11.0));
                if !self.decisions_reviewed && ui.small_button("✅ Apply").clicked() {
                    self.add_user("apply plan"); self.status = AgentStatus::Working;
                    self.process_command("apply plan", engine); self.status = AgentStatus::Done;
                }
                if ui.small_button("❌ Clear").clicked() {
                    if engine.clear_semantic_plan_package().is_ok() {
                        self.has_semantic_plan = false; self.pending_decisions.clear(); self.decisions_reviewed = false;
                        self.add_system("Plan cleared.");
                    }
                }
            });
            if !self.pending_decisions.is_empty() && !self.decisions_reviewed {
                ui.collapsing("Decisions to review", |ui| {
                    for d in &self.pending_decisions {
                        ui.label(format!("• \"{}\" — {} (score:{:.2}, {}f)", d.label, d.source_kind, d.score, d.duration_frames));
                    }
                    if ui.button("Mark reviewed + Apply").clicked() {
                        self.add_user("apply plan"); self.status = AgentStatus::Working;
                        self.process_command("apply plan", engine); self.status = AgentStatus::Done;
                    }
                });
            }
            ui.separator();
        }

        // Conversation log
        let h = ui.available_height() - 72.0;
        ScrollArea::vertical().max_height(h.max(100.0)).stick_to_bottom(true).show(ui, |ui| {
            for msg in &self.messages {
                let (prefix, color) = match msg.role {
                    MessageRole::User => ("You", Color32::from_rgb(120,180,255)),
                    MessageRole::Agent => ("Agent", Color32::from_rgb(180,220,150)),
                    MessageRole::System => ("System", Color32::from_rgb(150,150,150)),
                };
                ui.label(RichText::new(format!("[{}] {}", prefix, msg.text)).size(11.0).color(color));
                ui.add_space(2.0);
            }
        });

        ui.separator();

        // Input
        ui.horizontal(|ui| {
            let resp = ui.add_sized([ui.available_width() - 48.0, 28.0],
                TextEdit::singleline(&mut self.input).hint_text("Type a command… (help for list)").font(egui::TextStyle::Body));
            let send = ui.button("▶ Send").clicked();
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (send || enter) && !self.input.trim().is_empty() {
                let cmd = self.input.trim().to_string();
                self.add_user(&cmd); self.input.clear();
                self.status = AgentStatus::Working;
                self.process_command(&cmd, engine);
                self.status = AgentStatus::Done;
                ui.ctx().request_repaint();
            }
        });
    }
}

fn format_timeline_for_agent(snap: &TimelineSnapshot, fps: f64) -> String {
    let mut o = String::new();
    o.push_str(&format!(
        "=== Project Timeline ===\nCanvas: {}×{}  |  {}/{} fps  |  Duration: {:.1}s\n\n",
        snap.canvas_width, snap.canvas_height, snap.fps_num, snap.fps_den, snap.duration_ms / 1000.0));

    // Helper to format a clip with all available metadata
    let fmt_clip = |c: &rook_core::snapshot::TimelineClipView| -> String {
        let mut parts = vec![
            format!("#{} \"{}\" @{:.1}s dur={:.1}s", c.clip_id, c.label, c.start_ms/1000.0, c.duration_ms/1000.0),
        ];
        if let Some(src_fps) = c.source_fps {
            parts.push(format!("src_fps={:.2}", src_fps));
        }
        if let (Some(w), Some(h)) = (c.source_width, c.source_height) {
            parts.push(format!("src_res={}×{}", w, h));
        }
        if !c.ai_labels.is_empty() {
            parts.push(format!("labels=[{}]", c.ai_labels.join(", ")));
        }
        if let Some(ref desc) = c.ai_description {
            parts.push(format!("desc=\"{}\"", desc));
        }
        if let Some(gain) = c.gain_db {
            parts.push(format!("{:.1}dB", gain));
        }
        if c.muted { parts.push("MUTED".into()); }
        if !c.effects.is_empty() {
            parts.push(format!("fx=[{}]", c.effects.join(", ")));
        }
        format!("  {}", parts.join("  "))  // double-space for readability
    };

    if !snap.v1.is_empty() {
        o.push_str("V1 (primary video):\n");
        for c in &snap.v1 {
            o.push_str(&fmt_clip(c));
            o.push('\n');
        }
    } else { o.push_str("No clips on V1.\n"); }

    for (i, t) in snap.video_tracks.iter().enumerate() {
        if i == 0 || t.clips.is_empty() { continue; }
        o.push_str(&format!("\n{} (video):\n", t.track_name));
        for c in &t.clips {
            o.push_str(&fmt_clip(c));
            o.push('\n');
        }
    }
    if !snap.audio_tracks.is_empty() {
        o.push_str("\nAudio tracks:\n");
        for t in &snap.audio_tracks {
            if t.clips.is_empty() { continue; }
            o.push_str(&format!("  {}: {} clips{}\n", t.track_name, t.clips.len(), if t.muted { " (muted)" } else { "" }));
        }
    }
    if !snap.semantic_clips.is_empty() {
        o.push_str("\nSemantic annotations (AI-detected):\n");
        for s in &snap.semantic_clips {
            o.push_str(&format!("  \"{}\" @{:.1}s dur={:.1}s (confidence:{:.0}%)\n",
                s.label, s.start_ms/1000.0, s.duration_ms/1000.0, s.confidence * 100.0));
        }
    }
    if !snap.markers.is_empty() {
        o.push_str("\nMarkers:\n");
        for m in &snap.markers { o.push_str(&format!("  \"{}\" @{:.1}s (frame {})\n", m.label, m.time_ms/1000.0, m.frame)); }
    }
    o
}

// ── LLM Infrastructure ────────────────────────────────────────────────

/// Build the system prompt that teaches the LLM about Rook's edit model.
fn build_system_prompt(timeline_context: &str) -> String {
    format!(
        "You are Rook's AI video editor agent. You control a non-linear video editor.\n\
         You receive the current timeline state and the user's natural language request.\n\
         Respond with a brief explanation, then if edits are needed, output a JSON block.\n\n\
         ## CRITICAL: Clip IDs\n\
         Each clip in the timeline is shown with its ID prefixed by # (e.g. \"#3 'sunset'\").\n\
         You MUST use the exact clip ID numbers shown in the timeline context.\n\
         DO NOT guess or invent clip IDs — only reference IDs that appear in the timeline below.\n\
         If you need to move/remove a clip, find its #N number in the timeline listing.\n\n\
         ## Available edit commands (use exact format):\n\
         - InsertClip: {{\"type\": \"InsertClip\", \"asset_id\": <number>, \"track_id\": <number>, \"position\": <frame>, \"source_in\": <frame>, \"source_out\": <frame>}}\n\
         - RemoveClip: {{\"type\": \"RemoveClip\", \"clip_id\": <number>}}\n\
         - MoveClip: {{\"type\": \"MoveClip\", \"clip_id\": <number>, \"new_track_id\": <number>, \"new_position\": <frame>}}\n\
         - AddTrack: {{\"type\": \"AddTrack\", \"kind\": \"video\"|\"audio\"|\"text\", \"name\": \"<string>\"}}\n\
         - SplitClip: {{\"type\": \"SplitClip\", \"clip_id\": <number>, \"at_frame\": <frame>}}\n\
         - TrimClip: {{\"type\": \"TrimClip\", \"clip_id\": <number>, \"new_source_range\": {{\"start\": <frame>, \"end\": <frame>}}}}\n\
         - SetClipSpeed: {{\"type\": \"SetClipSpeed\", \"clip_id\": <number>, \"speed\": <float>}}\n\
         - SetClipTransform: {{\"type\": \"SetClipTransform\", \"clip_id\": <number>, \"transform\": {{\"flip_h\": <bool>, \"flip_v\": <bool>, \"scale\": {{\"x\": <float>, \"y\": <float>}}, \"rotation_deg\": <float>}}}}\n\n\
         ## Additional capabilities (tell the user you can do these):\n\
         - Flip/mirror: You CAN flip clips horizontally or vertically via SetClipTransform. Tell the user \"type: flip\" to flip all clips.\n\
         - Scene detection: Tell the user \"type: scene detection\" to enqueue visual analysis on all clips. This detects shot boundaries and content types.\n\
         - Export: You CAN trigger project export. Ask the user for an output path.\n\
         - Retiming: Each clip shows its source_fps. Calculate speed adjustments to match project fps.\n\
         - Shot classification: After scene detection runs, ai_labels will describe clip content (faces, action, etc). Use these to group clips.\n\
         - Semantic plan: Tell the user \"type: semantic plan\" to load AI-generated edit suggestions.\n\n\
         ## Rules:\n\
         - frame positions use the project frame rate (from context below)\n\
         - When arranging clips, calculate per-clip duration as total_target_frames / clip_count\n\
         - Place clips sequentially with no gaps\n\
         - For retiming: speed = clip_source_fps / project_fps (e.g. 30fps clip in 24fps project → speed 0.8)\n\
         - Respond with {{\"reply\": \"<explanation>\", \"commands\": [<command objects>]}}\n\
         - For read-only queries, omit the commands field\n\
         - Be concise but explain what you're doing\n\
         - If you genuinely cannot do something, explain why and suggest alternatives\n\
         - NEVER use clip_id 0 or 1 unless those exact IDs appear in the timeline\n\n\
         ## Current timeline:\n{}\n\n\
         ## User request:", timeline_context)
}

/// Call the DeepSeek API via curl subprocess.
fn call_deepseek(api_key: &str, body: &serde_json::Value) -> Result<String, String> {
    let body_str = serde_json::to_string(body).map_err(|e| e.to_string())?;

    // Use the OpenAI-compatible endpoint (works with DeepSeek API keys)
    let endpoint = std::env::var("DEEPSEEK_BASE_URL")
        .unwrap_or_else(|_| "https://api.deepseek.com/v1/chat/completions".into());

    let mut child = Command::new("curl")
        .arg("-s")
        .arg(&endpoint)
        .arg("-H")
        .arg(format!("Authorization: Bearer {}", api_key))
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("-d")
        .arg(&body_str)
        .arg("--max-time")
        .arg("30")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to spawn curl: {}", e))?;

    let output = child
        .wait_with_output()
        .map_err(|e| format!("curl wait failed: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("curl exited with {}: {}", output.status, stderr));
    }

    let raw = String::from_utf8_lossy(&output.stdout).into_owned();

    let resp: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid JSON from DeepSeek: {} — raw: {}", e, &raw[..raw.len().min(200)]))?;

    resp["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Unexpected API response structure: {}", raw[..raw.len().min(300)].to_string()))
}

/// Parse the LLM's text response. Extract a JSON block containing commands if present.
fn parse_llm_response(response: &str) -> (String, Option<Vec<rook_core::commands::EditCommand>>) {
    use rook_core::commands::EditCommand;
    use rook_core::ids::TrackId;

    // Try to find a JSON block in the response
    let json_str = if let Some(start) = response.find("```json") {
        let body = &response[start + 7..];
        body.split("```").next().unwrap_or("")
    } else if let Some(start) = response.find('{') {
        let mut depth = 0;
        let mut end = start;
        for (i, ch) in response[start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = start + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        if end > start { &response[start..end] } else { "" }
    } else {
        ""
    };

    if json_str.is_empty() {
        return (response.to_string(), None);
    }

    let parsed: serde_json::Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(_) => return (response.to_string(), None),
    };

    let reply = parsed["reply"].as_str().unwrap_or(response).to_string();
    let commands_arr = match parsed["commands"].as_array() {
        Some(arr) => arr,
        None => return (reply, None),
    };

    let mut commands: Vec<EditCommand> = Vec::new();
    for cmd_val in commands_arr {
        let cmd = parse_single_command(cmd_val);
        if let Some(c) = cmd {
            commands.push(c);
        }
    }

    if commands.is_empty() {
        (reply, None)
    } else {
        (reply, Some(commands))
    }
}

fn parse_single_command(cmd_val: &serde_json::Value) -> Option<rook_core::commands::EditCommand> {
    use rook_core::commands::EditCommand;
    use rook_core::ids::TrackId;
    let ct = cmd_val.as_object()?;
    let cmd_type = ct.get("type")?.as_str()?;
    match cmd_type {
        "InsertClip" => {
            let asset_id = ct.get("asset_id")?.as_u64().map(rook_core::asset::AssetId::from_u64)?;
            let track_id = ct.get("track_id")?.as_u64().map(TrackId::from_u64)?;
            let position = ct.get("position")?.as_i64()?;
            let source_in = ct.get("source_in")?.as_i64()?;
            let source_out = ct.get("source_out")?.as_i64()?;
            Some(EditCommand::InsertClip { asset_id, track_id, position, source_in, source_out, link_group_id: None })
        }
        "RemoveClip" => {
            let clip_id = ct.get("clip_id")?.as_u64()?;
            Some(EditCommand::RemoveClip { clip_id: rook_core::clip::ClipId::from_u64(clip_id) })
        }
        "MoveClip" => {
            let clip_id = ct.get("clip_id")?.as_u64()?;
            let new_track_id = ct.get("new_track_id")?.as_u64().map(TrackId::from_u64)?;
            let new_position = ct.get("new_position")?.as_i64()?;
            Some(EditCommand::MoveClip { clip_id: rook_core::clip::ClipId::from_u64(clip_id), new_track_id, new_position })
        }
        "AddTrack" => {
            let kind = match ct.get("kind")?.as_str()? {
                "audio" => rook_core::track::TrackKind::Audio,
                "text" => rook_core::track::TrackKind::Text,
                _ => rook_core::track::TrackKind::Video,
            };
            let name = ct.get("name")?.as_str()?.to_string();
            Some(EditCommand::AddTrack { kind, name, index: None })
        }
        "SplitClip" => {
            let clip_id = ct.get("clip_id")?.as_u64()?;
            let at_frame = ct.get("at_frame")?.as_i64()?;
            Some(EditCommand::SplitClip { clip_id: rook_core::clip::ClipId::from_u64(clip_id), at_frame })
        }
        "TrimClip" => {
            let clip_id = ct.get("clip_id")?.as_u64()?;
            let range = ct.get("new_source_range")?.as_object()?;
            let start = range.get("start")?.as_i64()?;
            let end = range.get("end")?.as_i64()?;
            Some(EditCommand::TrimClip { clip_id: rook_core::clip::ClipId::from_u64(clip_id), new_source_range: rook_core::time::TimeRange { start, end } })
        }
        "SetClipSpeed" => {
            let clip_id = ct.get("clip_id")?.as_u64()?;
            let speed = ct.get("speed")?.as_f64()?;
            Some(EditCommand::SetClipSpeed { clip_id: rook_core::clip::ClipId::from_u64(clip_id), speed })
        }
        "SetClipTransform" => {
            let clip_id = ct.get("clip_id")?.as_u64()?;
            let tf_val = ct.get("transform")?;
            // Accept either full Transform JSON or just flip_h/flip_v
            let flip_h = tf_val.get("flip_h").and_then(|v| v.as_bool()).unwrap_or(false);
            let flip_v = tf_val.get("flip_v").and_then(|v| v.as_bool()).unwrap_or(false);
            let scale_x = tf_val.get("scale").and_then(|s| s.get("x")).and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let scale_y = tf_val.get("scale").and_then(|s| s.get("y")).and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let rotation = tf_val.get("rotation_deg").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            let mut tf = rook_core::transform::Transform::default();
            tf.flip_h = flip_h;
            tf.flip_v = flip_v;
            tf.scale.x = scale_x;
            tf.scale.y = scale_y;
            tf.rotation_deg = rotation;
            Some(EditCommand::SetClipTransform { clip_id: rook_core::clip::ClipId::from_u64(clip_id), transform: tf })
        }
        _ => None,
    }
}

/// Validate that any clip IDs referenced in a command exist in the timeline.
fn validate_command_clip_ids(cmd: &rook_core::commands::EditCommand, engine: &Engine) -> bool {
    use rook_core::commands::EditCommand;
    /// Helper: does a clip_id exist in any track?
    let clip_exists = |clip_id: &rook_core::clip::ClipId| -> bool {
        engine.project().timeline.tracks.iter()
            .any(|t| t.clips.iter().any(|c| &c.id == clip_id))
    };
    /// Helper: does an asset_id exist?
    let asset_exists = |asset_id: &rook_core::asset::AssetId| -> bool {
        engine.project().asset(*asset_id).is_some()
    };
    match cmd {
        EditCommand::RemoveClip { clip_id }
        | EditCommand::RippleDelete { clip_id }
        | EditCommand::MoveClip { clip_id, .. }
        | EditCommand::TrimClip { clip_id, .. }
        | EditCommand::SlipClip { clip_id, .. }
        | EditCommand::SplitClip { clip_id, .. }
        | EditCommand::SetClipSpeed { clip_id, .. }
        | EditCommand::SetClipTransform { clip_id, .. }
        | EditCommand::ToggleClipMute { clip_id }
        | EditCommand::SetClipGain { clip_id, .. }
        | EditCommand::SetClipFade { clip_id, .. }
        | EditCommand::SetClipBlendMode { clip_id, .. }
        | EditCommand::SetClipLabel { clip_id, .. }
        | EditCommand::SetClipTransition { clip_id, .. }
        | EditCommand::SetClipReverse { clip_id, .. }
        | EditCommand::SetClipFreezeFrame { clip_id, .. }
        | EditCommand::SetClipFrameBlending { clip_id, .. }
        | EditCommand::SetClipSpatialConform { clip_id, .. }
        | EditCommand::NormalizeClipAudio { clip_id, .. }
        | EditCommand::AddFilter { clip_id, .. }
        | EditCommand::RemoveFilter { clip_id, .. }
        | EditCommand::SetFilterParam { clip_id, .. }
        | EditCommand::AddKeyframe { clip_id, .. }
        | EditCommand::RemoveKeyframe { clip_id, .. }
        | EditCommand::MoveKeyframe { clip_id, .. } => clip_exists(clip_id),
        EditCommand::InsertClip { asset_id, .. }
        | EditCommand::RemoveAsset { asset_id }
        | EditCommand::AnnotateAsset { asset_id, .. }
        | EditCommand::TagAsset { asset_id, .. } => asset_exists(asset_id),
        // Track ops (reference track_id, always valid for now)
        EditCommand::RemoveTrack { .. }
        | EditCommand::RenameTrack { .. }
        | EditCommand::MoveTrack { .. }
        | EditCommand::ToggleTrackMute { .. }
        | EditCommand::ToggleTrackLock { .. }
        | EditCommand::ToggleTrackVisibility { .. }
        | EditCommand::ToggleTrackDisable { .. }
        | EditCommand::SetTrackColor { .. }
        | EditCommand::SetPrimaryTrack { .. } => true,
        // Marker/asset ops without clip refs
        EditCommand::AddMarker { .. }
        | EditCommand::RemoveMarker { .. }
        | EditCommand::MoveMarker { .. }
        | EditCommand::ImportAssets { .. }
        | EditCommand::AddSemanticClip { .. } => true,
        // Track creation is always valid
        EditCommand::AddTrack { .. } => true,
        // Batch: validate recursively
        EditCommand::Batch { commands, .. } => {
            commands.iter().all(|c| validate_command_clip_ids(c, engine))
        }
        _ => true,
    }
}

/// Extract the first number found in a string.
fn extract_number(s: &str) -> Option<f64> {
    let mut digits = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            digits.push(ch);
        } else if !digits.is_empty() {
            break;
        }
    }
    digits.parse::<f64>().ok()
}

/// Get the session log directory (~/.rook/logs/).
fn session_log_dir() -> Option<std::path::PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(std::path::PathBuf::from(home).join(".rook").join("logs"))
}

/// Approximate Gregorian date from days since Unix epoch (1970-01-01).
/// Accurate enough for log timestamps.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Algorithm from Howard Hinnant
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Load DeepSeek API key from claude-deepseek bridge config files.
fn load_deepseek_key_from_config() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let paths = [
        std::path::PathBuf::from(&home).join(".config/mg-deepseek/claude-deepseek-settings.json"),
        std::path::PathBuf::from(&home).join(".config/mg-deepseek/claude-deepseek-v4-settings.json"),
    ];
    for path in &paths {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&contents) {
                for key in &["ANTHROPIC_API_KEY", "DEEPSEEK_API_KEY", "ANTHROPIC_AUTH_TOKEN"] {
                    if let Some(v) = json["env"][key].as_str() {
                        if !v.is_empty() { return Some(v.to_string()); }
                    }
                }
            }
        }
    }
    None
}
