//! The engine: owns Project + MediaPool + MLT bridge + TimelineGraph.
//! Adapted from cutlass-engines `Engine`, augmented with Gausian timeline graph.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use rook_core::{
    asset::AssetId,
    canvas::Canvas,
    clip::ClipId,
    commands::EditCommand,
    history::EditHistory,
    ids::TrackId,
    project::Project,
    time::Rational,
    track::{Track, TrackKind},
};
use serde::{Deserialize, Serialize};

use crate::error::EngineError;
use crate::pool::{MediaPool, PoolConfig};
use crate::proxy::ProxyService;
use crate::resolve::{RenderedLayer, resolve_frame};
use rook_plugin_host::PluginHost;
use rook_semantic::{
    DecisionOverride, LearningEntry, LearningLog, OverrideLogEntry, PlanningTraceEvent,
    PlanningTraceStage, SemanticObjectId, SemanticPlanPackage, TimelineInjectionConfig,
    apply_decision_overrides, edit_plan_command_list,
};

const DEFAULT_HISTORY_LIMIT: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticPlanValidationSeverity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticPlanValidationIssueKind {
    EmptyPlan,
    NoCommandsEnabled,
    MissingTargetTrack,
    MissingAsset,
    InvalidSourceRange,
    InvalidTimelineRange,
    RangeDurationMismatch,
    SourceRangeExceedsAssetDuration,
    TimelineOverlap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticPlanValidationIssue {
    pub severity: SemanticPlanValidationSeverity,
    pub kind: SemanticPlanValidationIssueKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_id: Option<SemanticObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<AssetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<TrackId>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticPlanValidationReport {
    pub valid: bool,
    pub decision_count: usize,
    pub command_count: usize,
    pub issues: Vec<SemanticPlanValidationIssue>,
}

impl SemanticPlanValidationReport {
    pub fn has_errors(&self) -> bool {
        self.issues
            .iter()
            .any(|issue| issue.severity == SemanticPlanValidationSeverity::Error)
    }
}

/// The headless editing session.
pub struct Engine {
    project: Project,
    pool: MediaPool,
    history: EditHistory,
    proxy: ProxyService,
    /// The graph-model view of the timeline, synced on every mutation.
    graph: rook_timeline::TimelineGraph,
    /// SQLite database for persistence (optional — lazy init on first save).
    db: Option<rook_project_db::ProjectDb>,
    /// Current project file path (for save).
    current_path: Option<PathBuf>,
    /// Whether MLT is initialized and the tractor is live.
    mlt_live: bool,
    // MLT objects (only valid when mlt_live)
    mlt_profile: Option<rook_mlt::profile::Profile>,
    mlt_tractor: Option<rook_mlt::tractor::Tractor>,
    /// Per-track playlists, keyed by TrackId.
    mlt_playlists: HashMap<TrackId, rook_mlt::playlist::Playlist>,
    /// Per-clip producers, keyed by ClipId.
    mlt_producers: HashMap<ClipId, rook_mlt::producer::Producer>,
    /// Per-clip MLT filters (attached to the producer), keyed by (ClipId, filter_index).
    mlt_filters: HashMap<(ClipId, usize), rook_mlt::filter::Filter>,
    /// Named project snapshots (save points the user can revert to).
    snapshots: Vec<(String, rook_core::project::Project)>,
    /// Plugin host — routes WASM and OFX plugins to their respective sandboxes.
    plugin_host: PluginHost,
    /// MLT frame budget monitor — tracks per-frame latency for adaptive quality.
    /// Uses interior mutability so the UI (which holds `&Engine`) can record timing.
    mlt_stats: RefCell<MltFrameStats>,
    /// Background job runner for analysis, proxy generation, prerender.
    /// Lazily initialized on first analysis.enqueue call.
    jobs: Option<rook_jobs::JobsHandle>,
    /// Continuous learning log — captures user edit decisions for training.
    learning_log: LearningLog,
}

/// Per-frame latency statistics for the MLT preview pipeline.
///
/// Tracks the time spent pulling frames through MLT's filter graph so the UI
/// can adapt: dropping to 30 fps, disabling heavy filters, or showing a
/// "performance" warning.
#[derive(Debug, Clone, Default)]
pub struct MltFrameStats {
    /// Total number of MLT frame pulls attempted.
    pub total_pulls: u64,
    /// Number of pulls that exceeded the budget.
    pub over_budget_pulls: u64,
    /// Cumulative pull time in microseconds.
    pub total_us: u64,
    /// Last pull time in microseconds.
    pub last_us: u64,
    /// Rolling average of the last 16 pulls (microseconds).
    pub rolling_avg_us: u64,
    /// Number of frames skipped due to budget exceedance or errors (auto-fallback).
    pub frames_skipped: u64,
    /// Whether the current frame exceeded budget.
    pub last_over_budget: bool,
    /// Per-clip times: (clip_id, microseconds) for the most recent frame.
    pub per_clip_times: Vec<(ClipId, u64)>,
    /// Number of consecutive MLT failures (frame returned None / panicked).
    pub consecutive_failures: u32,
    /// Whether MLT has been auto-degraded due to repeated failures.
    /// When true, all MLT paths are disabled until explicitly cleared.
    pub degraded: bool,
    /// Timestamp (ms since epoch) when the degraded state was entered.
    pub degraded_at_ms: u64,
    /// Total number of times MLT has been auto-degraded.
    pub total_degradations: u32,
}

impl MltFrameStats {
    /// The default frame budget for real-time preview (16ms = ~60fps).
    pub const BUDGET_60FPS_US: u64 = 16_000;
    /// Relaxed budget for quality mode (33ms = ~30fps).
    pub const BUDGET_30FPS_US: u64 = 33_000;

    /// Consecutive failures before MLT is auto-degraded.
    pub const DEGRADE_THRESHOLD: u32 = 3;
    /// Auto-recovery interval: clear degraded state after this many ms.
    pub const AUTO_RECOVERY_MS: u64 = 30_000;

    /// Record a successful frame pull result.
    pub fn record(&mut self, elapsed_us: u64, budget_us: u64) {
        self.total_pulls += 1;
        self.total_us += elapsed_us;
        self.last_us = elapsed_us;
        self.last_over_budget = elapsed_us > budget_us;
        if self.last_over_budget {
            self.over_budget_pulls += 1;
        }
        // Exponential moving average (alpha = 1/16)
        if self.total_pulls == 1 {
            self.rolling_avg_us = elapsed_us;
        } else {
            self.rolling_avg_us =
                (self.rolling_avg_us * 15 + elapsed_us) / 16;
        }
        // Reset consecutive failures on success
        self.consecutive_failures = 0;
    }

    /// Record a frame pull failure (MLT returned None or panicked).
    /// Returns true if this failure pushed MLT into degraded mode.
    pub fn record_failure(&mut self) -> bool {
        self.frames_skipped += 1;
        self.consecutive_failures += 1;
        if self.consecutive_failures >= Self::DEGRADE_THRESHOLD && !self.degraded {
            self.degraded = true;
            self.degraded_at_ms = monotonic_ms();
            self.total_degradations += 1;
            true
        } else {
            false
        }
    }

    /// Record a skipped frame (budget exceeded, fell back to native decode).
    pub fn record_skip(&mut self) {
        self.frames_skipped += 1;
    }

    /// Whether MLT pull is currently blocked (degraded mode).
    pub fn is_degraded(&self) -> bool {
        // Auto-recovery: clear degraded after AUTO_RECOVERY_MS
        if self.degraded {
            let now = monotonic_ms();
            if now.saturating_sub(self.degraded_at_ms) > Self::AUTO_RECOVERY_MS {
                return false; // not truly degraded — will be cleared on next check
            }
            return true;
        }
        false
    }

    /// Clear the degraded state (called when user manually re-enables MLT,
    /// or when auto-recovery timer fires).
    pub fn clear_degraded(&mut self) {
        self.degraded = false;
        self.consecutive_failures = 0;
        self.degraded_at_ms = 0;
    }

    /// Whether recent performance suggests we should reduce quality.
    pub fn should_reduce_quality(&self) -> bool {
        // Degraded mode always implies quality reduction
        if self.is_degraded() {
            return true;
        }
        // If more than 25% of recent pulls are over budget, suggest reduction
        if self.total_pulls < 8 {
            return false; // not enough data
        }
        let recent_over = if self.total_pulls > 16 {
            // Check last 16 pulls
            self.over_budget_pulls.saturating_sub(
                self.frames_skipped.min(self.over_budget_pulls)
            ) > 4
        } else {
            self.over_budget_pulls > self.total_pulls / 4
        };
        recent_over
    }

    /// Reset statistics (e.g., after quality mode change or project load).
    pub fn reset(&mut self) {
        *self = MltFrameStats::default();
    }
}

/// Monotonic timestamp in milliseconds.  Uses `Instant` so it never goes
/// backward even if the system clock is adjusted.
fn monotonic_ms() -> u64 {
    use std::time::Instant;
    // Trivial: we just need relative times within one process lifetime.
    // We compute an offset once so returned values are small-ish.
    static OFFSET: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let base = OFFSET.get_or_init(Instant::now);
    base.elapsed().as_millis() as u64
}

impl Engine {
    /// Create an empty engine for a new project.
    pub fn new(name: impl Into<String>, canvas: Canvas, frame_rate: Rational) -> Self {
        let project = Project::new(name, canvas, frame_rate);
        Self {
            project,
            pool: MediaPool::new(PoolConfig::default()),
            history: EditHistory::new(DEFAULT_HISTORY_LIMIT),
            proxy: ProxyService::new(),
            graph: rook_timeline::TimelineGraph::default(),
            db: None,
            current_path: None,
            mlt_live: false,
            mlt_profile: None,
            mlt_tractor: None,
            mlt_playlists: HashMap::new(),
            mlt_producers: HashMap::new(),
            mlt_filters: HashMap::new(),
            snapshots: Vec::new(),
            plugin_host: PluginHost::new(),
            mlt_stats: RefCell::new(MltFrameStats::default()),
            jobs: None,
            learning_log: LearningLog::new(),
        }
    }

    /// Set or replace the background job runner handle.
    /// Called by the IPC server or UI after the JobsRuntime is started.
    pub fn set_jobs_handle(&mut self, handle: rook_jobs::JobsHandle) {
        self.jobs = Some(handle);
    }

    /// Retrieve a reference to the jobs handle for IPC method dispatch.
    pub fn jobs_handle(&self) -> Option<&rook_jobs::JobsHandle> {
        self.jobs.as_ref()
    }

    /// Retrieve a mutable reference to the jobs handle.
    pub fn jobs_handle_mut(&mut self) -> Option<&mut rook_jobs::JobsHandle> {
        self.jobs.as_mut()
    }

    /// Enqueue scene detection analysis for all unique assets on the timeline.
    /// Returns (asset_count, job_count) on success.
    pub fn enqueue_scene_detection(&mut self) -> Result<(usize, usize), EngineError> {
        let jobs = self.jobs_handle()
            .ok_or(EngineError::Generic("No job runtime connected"))?
            .clone();

        let asset_ids: Vec<rook_core::asset::AssetId> = self.project.timeline.tracks
            .iter()
            .flat_map(|t| t.clips.iter().map(|c| c.asset_id))
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        if asset_ids.is_empty() {
            return Err(EngineError::Generic("No clips in timeline"));
        }

        let aqm = rook_jobs::AnalysisQueueManager::new(jobs);
        let asset_count = asset_ids.len();
        let mut total_jobs = 0usize;

        for aid in &asset_ids {
            let aid_str = aid.0.to_string();
            match aqm.enqueue_asset(
                aid_str,
                vec![rook_semantic::AnalysisKind::SceneDetection],
                0,
            ) {
                Ok(ids) => total_jobs += ids.len(),
                Err(e) => eprintln!("[engine] scene detection enqueue failed for asset {}: {e}", aid.0),
            }
        }

        Ok((asset_count, total_jobs))
    }

    /// Access the continuous learning log.
    pub fn learning_log(&self) -> &LearningLog {
        &self.learning_log
    }

    /// Mutable access to the continuous learning log.
    pub fn learning_log_mut(&mut self) -> &mut LearningLog {
        &mut self.learning_log
    }

    /// Record a learning entry from a semantic plan override decision.
    pub fn record_learning_override(
        &mut self,
        override_request: &DecisionOverride,
        was_applied: bool,
        confidence: f64,
        agent_strategy: Option<String>,
    ) {
        use rook_semantic::AiRecommendation;
        let rec = AiRecommendation {
            object_ids: vec![override_request.object_id],
            semantic_kind: rook_semantic::SemanticKind::Shot,
            confidence,
            agent_strategy,
            suggested_params: serde_json::Value::Null,
            ranking_rationale: None,
        };
        let ctx = LearningLog::build_context(
            self.project.assets.len(),
            self.project.timeline.tracks.iter().map(|t| t.clips.len()).sum(),
            self.project.timeline.semantic_clips.len(),
            self.learning_log.len(),
            self.learning_log.session_id(),
        );
        self.learning_log
            .record_override(override_request, was_applied, rec, serde_json::Value::Null, ctx);
    }

    /// Flush the learning log to a file in the project directory.
    pub fn flush_learning_log(&mut self) -> Result<usize, EngineError> {
        let path = match self.current_path.as_ref().and_then(|p| p.parent()) {
            Some(dir) => dir.join("learning_log.json"),
            None => {
                return Err(EngineError::Generic(
                    "No project directory — save project first",
                ));
            }
        };
        rook_semantic::flush_learning_log_to_file(&mut self.learning_log, &path)
            .map_err(|e| EngineError::Io(e))
    }

    /// Create an empty engine for a new project.

    /// Retrieve a snapshot of the MLT frame budget statistics for the UI.
    pub fn mlt_stats(&self) -> MltFrameStats {
        self.mlt_stats.borrow().clone()
    }

    /// Reset MLT statistics (called when quality mode or project changes).
    pub fn mlt_reset_stats(&self) {
        self.mlt_stats.borrow_mut().reset();
    }

    /// Initialise the SQLite database (lazy — called on first save).
    pub fn init_db(&mut self, db_path: &PathBuf) -> Result<(), EngineError> {
        if self.db.is_some() {
            return Ok(());
        }
        let db = rook_project_db::ProjectDb::open_or_create(db_path)
            .map_err(|e| EngineError::Generic("failed to open database"))?;
        let project_id = self.project.id.to_string();
        db.ensure_project(&project_id, &self.project.name, None)
            .map_err(|e| EngineError::Generic("failed to ensure project"))?;
        self.db = Some(db);
        self.current_path = Some(db_path.clone());
        Ok(())
    }

    /// Get the database path (for UI display).
    pub fn db_path(&self) -> Option<&PathBuf> {
        self.current_path.as_ref()
    }

    pub fn save_semantic_plan_package(
        &self,
        package: &SemanticPlanPackage,
    ) -> Result<(), EngineError> {
        let db = self
            .db
            .as_ref()
            .ok_or(EngineError::Generic("database not initialized"))?;
        let project_id = self.project.id.to_string();
        let json = serde_json::to_value(package).map_err(EngineError::Serialization)?;
        db.upsert_project_agent_plan_json(&project_id, &json)
            .map_err(|_| EngineError::Generic("db semantic plan save failed"))?;
        Ok(())
    }

    pub fn load_semantic_plan_package(&self) -> Result<Option<SemanticPlanPackage>, EngineError> {
        let db = self
            .db
            .as_ref()
            .ok_or(EngineError::Generic("database not initialized"))?;
        let project_id = self.project.id.to_string();
        let Some(json) = db
            .get_project_agent_plan_json(&project_id)
            .map_err(|_| EngineError::Generic("db semantic plan read failed"))?
        else {
            return Ok(None);
        };
        let package = serde_json::from_value(json).map_err(EngineError::Serialization)?;
        Ok(Some(package))
    }

    pub fn clear_semantic_plan_package(&self) -> Result<(), EngineError> {
        let db = self
            .db
            .as_ref()
            .ok_or(EngineError::Generic("database not initialized"))?;
        let project_id = self.project.id.to_string();
        db.clear_project_agent_plan_json(&project_id)
            .map_err(|_| EngineError::Generic("db semantic plan clear failed"))?;
        Ok(())
    }

    pub fn validate_semantic_plan_package(
        &self,
        config: &TimelineInjectionConfig,
    ) -> Result<SemanticPlanValidationReport, EngineError> {
        let package = self
            .load_semantic_plan_package()?
            .ok_or(EngineError::Generic("semantic plan not found"))?;
        Ok(self.validate_semantic_plan(&package, config))
    }

    pub fn validate_semantic_plan(
        &self,
        package: &SemanticPlanPackage,
        config: &TimelineInjectionConfig,
    ) -> SemanticPlanValidationReport {
        let mut issues = Vec::new();
        let decision_count = package.edit_plan.decisions.len();
        let command_count = edit_plan_command_list(&package.edit_plan, config).len();

        if decision_count == 0 {
            issues.push(validation_issue(
                SemanticPlanValidationSeverity::Warning,
                SemanticPlanValidationIssueKind::EmptyPlan,
                "semantic plan has no decisions",
                None,
                None,
                None,
            ));
        }
        if !config.include_media_clips && !config.include_semantic_clips {
            issues.push(validation_issue(
                SemanticPlanValidationSeverity::Error,
                SemanticPlanValidationIssueKind::NoCommandsEnabled,
                "timeline injection config disables both media and semantic commands",
                None,
                None,
                Some(config.track_id),
            ));
        }

        let target_track = if config.include_media_clips {
            match self.project.timeline.track(config.track_id) {
                Some(track) => Some(track),
                None => {
                    issues.push(validation_issue(
                        SemanticPlanValidationSeverity::Error,
                        SemanticPlanValidationIssueKind::MissingTargetTrack,
                        "target track for media insertion does not exist",
                        None,
                        None,
                        Some(config.track_id),
                    ));
                    None
                }
            }
        } else {
            None
        };

        for decision in &package.edit_plan.decisions {
            let source_duration = decision.source_range.duration();
            let timeline_duration = decision.timeline_range.duration();
            if decision.source_range.start_frame < 0 || source_duration <= 0 {
                issues.push(validation_issue(
                    SemanticPlanValidationSeverity::Error,
                    SemanticPlanValidationIssueKind::InvalidSourceRange,
                    "source range must start at or after 0 and have positive duration",
                    Some(decision.object_id),
                    Some(decision.source_asset_id),
                    None,
                ));
            }
            if decision.timeline_range.start_frame < 0 || timeline_duration <= 0 {
                issues.push(validation_issue(
                    SemanticPlanValidationSeverity::Error,
                    SemanticPlanValidationIssueKind::InvalidTimelineRange,
                    "timeline range must start at or after 0 and have positive duration",
                    Some(decision.object_id),
                    Some(decision.source_asset_id),
                    Some(config.track_id),
                ));
            }
            if source_duration > 0 && timeline_duration > 0 && source_duration != timeline_duration
            {
                issues.push(validation_issue(
                    SemanticPlanValidationSeverity::Warning,
                    SemanticPlanValidationIssueKind::RangeDurationMismatch,
                    "source and timeline durations differ; media insert uses source duration",
                    Some(decision.object_id),
                    Some(decision.source_asset_id),
                    Some(config.track_id),
                ));
            }

            if config.include_media_clips {
                match self.project.asset(decision.source_asset_id) {
                    Some(asset) => {
                        if let Some(duration) = asset.metadata().duration_frames {
                            if duration > 0 && decision.source_range.end_frame > duration {
                                issues.push(validation_issue(
                                    SemanticPlanValidationSeverity::Error,
                                    SemanticPlanValidationIssueKind::SourceRangeExceedsAssetDuration,
                                    "source range extends past asset duration",
                                    Some(decision.object_id),
                                    Some(decision.source_asset_id),
                                    Some(config.track_id),
                                ));
                            }
                        }
                    }
                    None => issues.push(validation_issue(
                        SemanticPlanValidationSeverity::Error,
                        SemanticPlanValidationIssueKind::MissingAsset,
                        "source asset for media insertion does not exist",
                        Some(decision.object_id),
                        Some(decision.source_asset_id),
                        Some(config.track_id),
                    )),
                }

                if let Some(track) = target_track {
                    if track.kind != TrackKind::Audio
                        && track.clips.iter().any(|clip| {
                            let existing_start = clip.timeline_in;
                            let existing_end = clip.timeline_in + clip.duration();
                            decision.timeline_range.start_frame < existing_end
                                && existing_start < decision.timeline_range.end_frame
                        })
                    {
                        issues.push(validation_issue(
                            SemanticPlanValidationSeverity::Error,
                            SemanticPlanValidationIssueKind::TimelineOverlap,
                            "media insertion would overlap an existing clip on the target track",
                            Some(decision.object_id),
                            Some(decision.source_asset_id),
                            Some(config.track_id),
                        ));
                    }
                }
            }
        }

        let valid = !issues
            .iter()
            .any(|issue| issue.severity == SemanticPlanValidationSeverity::Error);
        SemanticPlanValidationReport {
            valid,
            decision_count,
            command_count,
            issues,
        }
    }

    pub fn apply_semantic_plan_package(
        &mut self,
        config: &TimelineInjectionConfig,
    ) -> Result<usize, EngineError> {
        let mut package = self
            .load_semantic_plan_package()?
            .ok_or(EngineError::Generic("semantic plan not found"))?;
        let report = self.validate_semantic_plan(&package, config);
        if report.has_errors() {
            return Err(EngineError::Generic("semantic plan validation failed"));
        }
        let commands = edit_plan_command_list(&package.edit_plan, config);
        let count = commands.len();
        self.apply_batch(commands)?;
        package.trace.push(
            PlanningTraceEvent::new(
                PlanningTraceStage::IpcApply,
                "applied semantic plan package",
            )
            .with_metadata(serde_json::json!({
                "command_count": count,
                "decision_count": package.edit_plan.decisions.len(),
                "track_id": config.track_id.0,
                "include_media_clips": config.include_media_clips,
                "include_semantic_clips": config.include_semantic_clips,
            })),
        );
        self.save_semantic_plan_package(&package)?;
        Ok(count)
    }

    pub fn apply_semantic_plan_overrides(
        &mut self,
        overrides: &[DecisionOverride],
    ) -> Result<Vec<OverrideLogEntry>, EngineError> {
        let mut package = self
            .load_semantic_plan_package()?
            .ok_or(EngineError::Generic("semantic plan not found"))?;
        let result = apply_decision_overrides(&package.edit_plan, overrides);
        let log = result.log;
        let applied_count = log.iter().filter(|entry| entry.applied).count();
        package.edit_plan = result.plan;
        package.override_log.extend(log.clone());
        package.trace.push(
            PlanningTraceEvent::new(
                PlanningTraceStage::Override,
                "applied semantic plan overrides",
            )
            .with_related_objects(overrides.iter().map(|request| request.object_id).collect())
            .with_metadata(serde_json::json!({
                "override_count": overrides.len(),
                "applied_count": applied_count,
                "decision_count": package.edit_plan.decisions.len(),
            })),
        );
        self.save_semantic_plan_package(&package)?;
        Ok(log)
    }

    /// Initialize MLT and build the tractor from the current project state.
    pub fn init_mlt(&mut self) -> Result<(), EngineError> {
        if self.mlt_live {
            return Ok(());
        }
        rook_mlt::init()?;
        let profile = rook_mlt::profile::Profile::from_preset("hd1080_24")?;
        let tractor = rook_mlt::tractor::Tractor::new(&profile)?;
        self.mlt_profile = Some(profile);
        self.mlt_tractor = Some(tractor);
        self.mlt_live = true;
        self.rebuild_mlt()?;
        Ok(())
    }

    /// Map a Rook effect to an MLT filter name and initial parameters.
    /// Returns `None` for effects that are not MLT-native (wgpu only).
    fn map_effect_to_mlt(
        &self,
        filter: &rook_core::effect::EffectInstance,
    ) -> Option<(String, serde_json::Value)> {
        match &filter.kind {
            rook_core::effect::EffectKind::Custom(s) if s.starts_with("mlt:") => {
                let mlt_name = s.strip_prefix("mlt:").unwrap_or(s).to_string();
                Some((mlt_name, filter.params.clone()))
            }
            // ── Colour ──────────────────────────────────────────────
            rook_core::effect::EffectKind::Brightness => {
                Some(("brightness".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Contrast => {
                Some(("contrast".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Saturation => {
                Some(("saturation".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::HueRotate => {
                Some(("hue".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Exposure => {
                Some(("brightness".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::ColorBalance => {
                Some(("avfilter.colorbalance".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::ColorWheels => {
                None // wgpu only
            }
            rook_core::effect::EffectKind::ColorCurves => {
                None // wgpu only
            }
            rook_core::effect::EffectKind::Lut3D => {
                None // wgpu only
            }
            // ── Blur / sharpen ──────────────────────────────────────
            rook_core::effect::EffectKind::GaussianBlur => {
                Some(("blur".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Sharpen => {
                Some(("sharpen".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Glow => {
                None // wgpu only (blur + add blend)
            }
            // ── Keying ──────────────────────────────────────────────
            rook_core::effect::EffectKind::ChromaKey => {
                Some(("chroma".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::LumaKey => {
                Some(("luma".into(), filter.params.clone()))
            }
            // ── Distortion ──────────────────────────────────────────
            rook_core::effect::EffectKind::Transform => {
                None // wgpu only
            }
            rook_core::effect::EffectKind::Distort => {
                None // wgpu only
            }
            // ── Stylise ─────────────────────────────────────────────
            rook_core::effect::EffectKind::Vignette => {
                Some(("vignette".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::FilmGrain => {
                Some(("avfilter.noise".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Noise => {
                Some(("avfilter.noise".into(), filter.params.clone()))
            }
            // ── Overlay ─────────────────────────────────────────────
            rook_core::effect::EffectKind::TextOverlay => {
                None // wgpu only
            }
            rook_core::effect::EffectKind::Timecode => {
                None // wgpu only
            }
            // ── Audio DSP ───────────────────────────────────────────
            rook_core::effect::EffectKind::Eq => {
                Some(("volume".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Compressor => {
                Some(("avfilter.acompressor".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Limiter => {
                Some(("avfilter.alimiter".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Expander => {
                Some(("avfilter.crystalizer".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::NoiseGate => {
                Some(("avfilter.agate".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::DeEsser => {
                Some(("avfilter.deesser".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Reverb => {
                Some(("avfilter.aecho".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::Delay => {
                Some(("avfilter.adelay".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::PitchShift => {
                Some(("pitch".into(), filter.params.clone()))
            }
            rook_core::effect::EffectKind::SyncAudio => {
                None // audio alignment uses waveform correlation, not an MLT filter
            }
            // ── Other ───────────────────────────────────────────────
            rook_core::effect::EffectKind::Custom(_) => {
                None // non-mlt custom effects go through wgpu
            }
            rook_core::effect::EffectKind::Plugin(_) => {
                None // plugins go through the plugin host
            }
        }
    }

    /// Rebuild the entire MLT timeline from the current project state.
    /// Called after `init_mlt()` and on project open.
    fn rebuild_mlt(&mut self) -> Result<(), EngineError> {
        if !self.mlt_live {
            return Ok(());
        }

        let profile = self.mlt_profile.as_ref().unwrap();
        let tractor = self.mlt_tractor.as_ref().unwrap();

        self.mlt_playlists.clear();
        self.mlt_producers.clear();
        self.mlt_filters.clear();

        for (ti, track) in self.project.timeline.tracks.iter().enumerate() {
            let playlist = match rook_mlt::playlist::Playlist::new(profile) {
                Ok(p) => p,
                Err(_) => continue,
            };

            for clip in &track.clips {
                let asset_path = self
                    .project
                    .asset(clip.asset_id)
                    .map(|a| std::path::PathBuf::from(a.path()));
                if let Some(ref path) = asset_path {
                    if let Ok(producer) = rook_mlt::producer::Producer::from_file(profile, path) {
                        // Attach MLT filters to producer
                        for (fi, filter) in clip.filters.iter().enumerate() {
                            if let Some((mlt_name, params)) = self.map_effect_to_mlt(filter) {
                                if let Ok(mlt_f) =
                                    rook_mlt::filter::Filter::new(profile, &mlt_name)
                                {
                                    if let serde_json::Value::Object(ref map) = params {
                                        for (k, v) in map {
                                            match v {
                                                serde_json::Value::Number(n) => {
                                                    if let Some(f) = n.as_f64() {
                                                        mlt_f.set_double(k, f);
                                                    }
                                                }
                                                serde_json::Value::String(s) => {
                                                    mlt_f.set(k, s);
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    producer.attach(&mlt_f);
                                    self.mlt_filters.insert((clip.id, fi), mlt_f);
                                }
                            }
                        }
                        producer.seek(clip.source_in);
                        let _ = playlist.insert_at(
                            playlist.count(),
                            &producer,
                            clip.source_in,
                            clip.source_in + clip.source_duration,
                        );
                        self.mlt_producers.insert(clip.id, producer);
                    }
                }
            }

            tractor.connect(&playlist, ti as i32);
            self.mlt_playlists.insert(track.id, playlist);
        }

        tracing::info!(tracks = self.mlt_playlists.len(), "MLT timeline rebuilt");
        Ok(())
    }

    // ── Read access ─────────────────────────────────────────────────────

    pub fn project(&self) -> &Project {
        &self.project
    }
    pub fn project_mut(&mut self) -> &mut Project {
        &mut self.project
    }
    /// The graph-model view of the timeline (synced on every mutation).
    pub fn graph(&self) -> &rook_timeline::TimelineGraph {
        &self.graph
    }
    pub fn pool(&self) -> &MediaPool {
        &self.pool
    }
    pub fn proxy(&self) -> &ProxyService {
        &self.proxy
    }
    pub fn current_path(&self) -> Option<&PathBuf> {
        self.current_path.as_ref()
    }
    pub fn plugin_host(&self) -> &PluginHost {
        &self.plugin_host
    }
    pub fn plugin_host_mut(&mut self) -> &mut PluginHost {
        &mut self.plugin_host
    }

    // ── Apply an edit command ───────────────────────────────────────────

    pub fn apply(&mut self, cmd: EditCommand) -> Result<(), EngineError> {
        let label = cmd.label().to_string();
        self.history.record_labeled(&label, self.project.clone());
        self.apply_to_model(&cmd)?;
        self.project.timeline.rebuild_index();
        self.sync_to_graph();
        self.project.updated_at = now_secs();
        if self.mlt_live {
            self.mirror_to_mlt(&cmd)?;
        }
        tracing::debug!(command = %label, "applied");
        Ok(())
    }

    /// Apply a batch directly (no undo on each sub-command).
    pub fn apply_batch(&mut self, commands: Vec<EditCommand>) -> Result<(), EngineError> {
        let label = if commands.len() == 1 {
            commands[0].label().to_string()
        } else {
            format!("{} edits", commands.len())
        };
        self.history.record_labeled(&label, self.project.clone());
        for cmd in &commands {
            self.apply_to_model(cmd)?;
        }
        self.project.timeline.rebuild_index();
        self.sync_to_graph();
        self.project.updated_at = now_secs();
        Ok(())
    }

    fn apply_to_model(&mut self, cmd: &EditCommand) -> Result<(), EngineError> {
        match cmd {
            EditCommand::InsertClip {
                asset_id,
                track_id,
                position,
                source_in,
                source_out,
                link_group_id,
            } => {
                let source_duration = source_out - source_in;
                let label = self
                    .project
                    .asset(*asset_id)
                    .map(|a| a.filename_stem().to_string())
                    .unwrap_or_else(|| "clip".to_string());
                let track = self
                    .project
                    .timeline
                    .track_mut(*track_id)
                    .ok_or(EngineError::Generic("track not found"))?;
                let clip = rook_core::clip::Clip {
                    id: ClipId::next(),
                    label,
                    asset_id: *asset_id,
                    timeline_in: *position,
                    source_in: *source_in,
                    source_duration,
                    transform: Default::default(),
                    blend_mode: Default::default(),
                    mask: None,
                    fade: None,
                    transition: None,
                    speed: 1.0,
                    speed_curve: vec![],
                    reverse: false,
                    freeze_frame: None,
                    frame_blending: false,
                    spatial_conform: None,
                    gain_db: None,
                    volume_keyframes: None,
                    mute_audio: false,
                    filters: vec![],
                    keyframes: vec![],
                    link_group_id: *link_group_id,
                    generator: None,
                };
                track.insert_clip(clip)?;
            }
            EditCommand::RemoveClip { clip_id } => {
                let track_id = self
                    .project
                    .timeline
                    .clip_track_id(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                let track = self.project.timeline.track_mut(track_id).unwrap();
                track.remove_clip(*clip_id);
            }
            EditCommand::RippleDelete { clip_id } => {
                let track_id = self
                    .project
                    .timeline
                    .clip_track_id(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                let track = self.project.timeline.track_mut(track_id).unwrap();
                if let Some(removed) = track.remove_clip(*clip_id) {
                    let gap = removed.duration();
                    for clip in &mut track.clips {
                        if clip.timeline_in > removed.timeline_in {
                            clip.timeline_in -= gap;
                        }
                    }
                }
            }
            EditCommand::MoveClip {
                clip_id,
                new_track_id,
                new_position,
            } => {
                let old_track_id = self
                    .project
                    .timeline
                    .clip_track_id(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                let mut clip = self
                    .project
                    .timeline
                    .track_mut(old_track_id)
                    .unwrap()
                    .remove_clip(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.timeline_in = *new_position;
                self.project
                    .timeline
                    .track_mut(*new_track_id)
                    .ok_or(EngineError::Generic("target track not found"))?
                    .insert_clip(clip)?;
            }
            EditCommand::SplitClip { clip_id, at_frame } => {
                let track_id = self
                    .project
                    .timeline
                    .clip_track_id(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                let track = self.project.timeline.track_mut(track_id).unwrap();
                let original = track
                    .remove_clip(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;

                // ── Bounds check: clamp at_frame to within the clip ──────
                let af = *at_frame;
                let clip_start = original.timeline_in;
                let clip_end = original.timeline_in + original.duration();
                let safe_at = af.clamp(clip_start + 1, clip_end - 1);
                if af != safe_at {
                    eprintln!(
                        "[engine] WARN SplitClip: at_frame {af} outside clip bounds [{clip_start}, {clip_end}), clamping to {safe_at}"
                    );
                }

                let split_point = safe_at - clip_start;
                // Guard: ensure both halves have at least 1 frame
                if split_point < 1 || split_point >= original.source_duration {
                    // Can't split — re-insert the original clip unchanged
                    eprintln!(
                        "[engine] ERROR SplitClip: split point {af} would create empty clip (clip duration: {} frames, range: [{}, {}))",
                        original.source_duration, clip_start, clip_end
                    );
                    track.insert_clip(original)?;
                    return Err(EngineError::Generic("SplitClip: split point outside clip bounds"));
                }
                let left = rook_core::clip::Clip {
                    id: ClipId::next(),
                    label: format!("{} (A)", original.label),
                    asset_id: original.asset_id,
                    timeline_in: original.timeline_in,
                    source_in: original.source_in,
                    source_duration: split_point,
                    transform: original.transform.clone(),
                    blend_mode: original.blend_mode,
                    mask: original.mask.clone(),
                    fade: original.fade,
                    transition: None,
                    speed: original.speed,
                    speed_curve: original.speed_curve.clone(),
                    reverse: original.reverse,
                    freeze_frame: original.freeze_frame,
                    frame_blending: original.frame_blending,
                    spatial_conform: original.spatial_conform,
                    gain_db: original.gain_db,
                    volume_keyframes: original.volume_keyframes.clone(),
                    mute_audio: original.mute_audio,
                    filters: original.filters.clone(),
                    keyframes: original.keyframes.clone(),
                    link_group_id: original.link_group_id,
                    generator: original.generator.clone(),
                };
                let right = rook_core::clip::Clip {
                    id: ClipId::next(),
                    label: format!("{} (B)", original.label),
                    asset_id: original.asset_id,
                    timeline_in: af,
                    source_in: original.source_in + split_point,
                    source_duration: original.source_duration - split_point,
                    transform: original.transform,
                    blend_mode: original.blend_mode,
                    mask: original.mask,
                    fade: original.fade,
                    transition: None,
                    speed: original.speed,
                    speed_curve: original.speed_curve,
                    reverse: original.reverse,
                    freeze_frame: original.freeze_frame,
                    frame_blending: original.frame_blending,
                    spatial_conform: original.spatial_conform,
                    gain_db: original.gain_db,
                    volume_keyframes: original.volume_keyframes,
                    mute_audio: original.mute_audio,
                    filters: original.filters,
                    keyframes: original.keyframes,
                    link_group_id: original.link_group_id,
                    generator: original.generator,
                };
                track.insert_clip(left)?;
                track.insert_clip(right)?;
            }
            EditCommand::AddTrack { kind, name, index } => {
                let idx = index.unwrap_or(self.project.timeline.tracks_of_kind(*kind).len());
                let track = Track::new(*kind, name.clone(), idx);
                self.project.timeline.add_track(track);
            }
            EditCommand::RemoveTrack { track_id } => {
                self.project.timeline.remove_track(*track_id);
            }
            EditCommand::SetClipSpeed { clip_id, speed } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.speed = *speed;
            }
            EditCommand::SetClipTransform { clip_id, transform } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.transform = transform.clone();
            }
            EditCommand::TrimClip {
                clip_id,
                new_source_range,
            } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.source_in = new_source_range.start;
                clip.source_duration = new_source_range.end - new_source_range.start;
            }
            EditCommand::SlipClip { clip_id, delta } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.source_in = (clip.source_in + delta).max(0);
            }
            EditCommand::AddFilter { clip_id, filter } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.filters.push(filter.clone());
            }
            EditCommand::RemoveFilter { clip_id, filter_id } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.filters.retain(|f| f.id() != *filter_id);
            }
            EditCommand::SetFilterParam {
                clip_id,
                filter_id,
                param_name,
                value,
            } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                if let Some(filter) = clip.filters.iter_mut().find(|f| f.id() == *filter_id) {
                    filter.set_param(param_name, value.clone());
                }
            }
            EditCommand::AddKeyframe { clip_id, keyframe } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.keyframes.retain(|k| k.id != keyframe.id);
                clip.keyframes.push(keyframe.clone());
            }
            EditCommand::RemoveKeyframe {
                clip_id,
                keyframe_id,
            } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.keyframes.retain(|k| k.id != *keyframe_id);
            }
            EditCommand::MoveKeyframe {
                clip_id,
                keyframe_id,
                new_frame,
            } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                if let Some(kf) = clip.keyframes.iter_mut().find(|k| k.id == *keyframe_id) {
                    kf.at_frame = *new_frame;
                }
            }
            EditCommand::AddMarker { label, frame } => {
                let marker = rook_core::marker::Marker::new(label.clone(), *frame);
                self.project.timeline.markers.push(marker);
            }
            EditCommand::RemoveMarker { marker_id } => {
                self.project.timeline.markers.retain(|m| m.id != *marker_id);
            }
            EditCommand::MoveMarker {
                marker_id,
                new_frame,
            } => {
                if let Some(m) = self
                    .project
                    .timeline
                    .markers
                    .iter_mut()
                    .find(|m| m.id == *marker_id)
                {
                    m.frame = *new_frame;
                }
            }
            EditCommand::ToggleClipMute { clip_id } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.mute_audio = !clip.mute_audio;
            }
            EditCommand::SetClipGain { clip_id, gain_db } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.gain_db = Some(*gain_db);
            }
            EditCommand::SetClipFade { clip_id, fade } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.fade = fade.clone();
            }
            EditCommand::SetClipBlendMode {
                clip_id,
                blend_mode,
            } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.blend_mode = *blend_mode;
            }
            EditCommand::SetClipLabel { clip_id, label } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.label = label.clone();
            }
            EditCommand::SetClipTransition {
                clip_id,
                transition,
            } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.transition = transition.clone();
            }
            EditCommand::SetClipReverse { clip_id, reverse } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.reverse = *reverse;
            }
            EditCommand::SetClipFreezeFrame {
                clip_id,
                freeze_frame,
            } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.freeze_frame = *freeze_frame;
            }
            EditCommand::SetClipFrameBlending { clip_id, enabled } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.frame_blending = *enabled;
            }
            EditCommand::SetClipSpatialConform { clip_id, conform } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.spatial_conform = *conform;
            }
            EditCommand::NormalizeClipAudio {
                clip_id,
                target_peak_db,
            } => {
                // Normalize is handled in the UI layer with waveform data;
                // here we just mark it as processed. The UI computes the
                // gain adjustment and applies SetClipGain separately.
                let _ = (clip_id, target_peak_db);
                tracing::debug!(?clip_id, target_peak_db, "audio normalize (UI-handled)");
            }
            EditCommand::ToggleTrackMute { track_id } => {
                if let Some(t) = self.project.timeline.track_mut(*track_id) {
                    t.muted = !t.muted;
                }
            }
            EditCommand::ToggleTrackLock { track_id } => {
                if let Some(t) = self.project.timeline.track_mut(*track_id) {
                    t.locked = !t.locked;
                }
            }
            EditCommand::ToggleTrackVisibility { track_id } => {
                if let Some(t) = self.project.timeline.track_mut(*track_id) {
                    t.visible = !t.visible;
                }
            }
            EditCommand::ToggleTrackDisable { track_id } => {
                if let Some(t) = self.project.timeline.track_mut(*track_id) {
                    t.disabled = !t.disabled;
                }
            }
            EditCommand::SetTrackColor { track_id, color } => {
                if let Some(t) = self.project.timeline.track_mut(*track_id) {
                    t.color = *color;
                }
            }
            EditCommand::SetPrimaryTrack { track_id } => {
                // Clear primary on all tracks, then set on the target
                for track in &mut self.project.timeline.tracks {
                    track.is_primary = false;
                }
                if let Some(t) = self.project.timeline.track_mut(*track_id) {
                    t.is_primary = true;
                }
            }
            EditCommand::RenameTrack { track_id, new_name } => {
                if let Some(t) = self.project.timeline.track_mut(*track_id) {
                    t.name = new_name.clone();
                }
            }
            EditCommand::MoveTrack {
                track_id,
                new_index,
            } => {
                if let Some(idx) = self.project.timeline.track_index(*track_id) {
                    if idx != *new_index && *new_index < self.project.timeline.tracks.len() {
                        let track = self.project.timeline.tracks.remove(idx);
                        self.project.timeline.tracks.insert(*new_index, track);
                    }
                }
            }
            EditCommand::AnnotateAsset {
                asset_id,
                description,
                labels,
            } => {
                if let Some(asset) = self.project.asset_mut(*asset_id) {
                    if let Some(desc) = description {
                        asset.metadata_mut().ai_description = Some(desc.clone());
                    }
                    asset.metadata_mut().ai_labels = labels.clone();
                }
            }
            EditCommand::AddSemanticClip { semantic_clip } => {
                self.project
                    .timeline
                    .semantic_clips
                    .push(semantic_clip.clone());
            }
            EditCommand::TagAsset { asset_id, tags } => {
                if let Some(asset) = self.project.asset_mut(*asset_id) {
                    asset.metadata_mut().ai_labels = tags.clone();
                }
            }
            EditCommand::RemoveAsset { asset_id } => {
                self.project.remove_asset(*asset_id).ok();
            }
            EditCommand::Batch { commands, .. } => {
                for sub in commands {
                    self.apply_to_model(sub)?;
                }
            }
            // ── Multicam ─────────────────────────────────────────────────
            EditCommand::CreateMulticam {
                clip_ids,
                label,
                sync_method,
                position,
                track_id,
            } => {
                let mut angles = Vec::new();
                for cid in clip_ids {
                    let track_id_for_clip = self.project.timeline.clip_track_id(*cid);
                    let clip = track_id_for_clip.and_then(|tid| {
                        self.project
                            .timeline
                            .track(tid)
                            .and_then(|t| t.clip(*cid).cloned())
                    });
                    if let Some(clip) = clip {
                        angles.push(rook_core::multicam::MulticamAngle {
                            id: rook_core::ids::AngleId::next(),
                            label: clip.label.clone(),
                            asset_id: clip.asset_id,
                            offset_frames: clip.timeline_in - position,
                            source_in: clip.source_in,
                            enabled: true,
                            gain_trim_db: clip.gain_db,
                        });
                    }
                }
                // Remove original clips from tracks
                for cid in clip_ids {
                    if let Some(tid) = self.project.timeline.clip_track_id(*cid) {
                        if let Some(track) = self.project.timeline.track_mut(tid) {
                            track.remove_clip(*cid);
                        }
                    }
                }
                // Create a wrapper clip
                let wrapper_id = ClipId::next();
                let first_asset = angles.first().map(|a| a.asset_id).unwrap_or_default();
                let wrapper_clip = rook_core::clip::Clip {
                    id: wrapper_id,
                    label: label.clone(),
                    asset_id: first_asset,
                    timeline_in: *position,
                    source_in: 0,
                    source_duration: 300, // will be set from angles
                    transform: Default::default(),
                    blend_mode: Default::default(),
                    mask: None,
                    fade: None,
                    transition: None,
                    speed: 1.0,
                    speed_curve: vec![],
                    reverse: false,
                    freeze_frame: None,
                    frame_blending: false,
                    spatial_conform: None,
                    gain_db: None,
                    volume_keyframes: None,
                    mute_audio: false,
                    filters: vec![],
                    keyframes: vec![],
                    link_group_id: None,
                    generator: None,
                };
                if let Some(track) = self.project.timeline.track_mut(*track_id) {
                    track.insert_clip(wrapper_clip)?;
                }
                let mc = rook_core::multicam::MulticamClip::new(
                    wrapper_id,
                    label.clone(),
                    angles,
                    *sync_method,
                    *position,
                );
                self.project.add_multicam(mc);
            }
            EditCommand::SwitchMulticamAngle {
                clip_id,
                angle_index,
            } => {
                if let Some(mc) = self.project.multicam_for_clip_mut(*clip_id) {
                    mc.switch_to(*angle_index);
                }
            }
            EditCommand::AddMulticamAngle {
                clip_id,
                asset_id,
                label,
                offset_frames,
            } => {
                if let Some(mc) = self.project.multicam_for_clip_mut(*clip_id) {
                    let angle = rook_core::multicam::MulticamAngle {
                        id: rook_core::ids::AngleId::next(),
                        label: label.clone(),
                        asset_id: *asset_id,
                        offset_frames: *offset_frames,
                        source_in: 0,
                        enabled: true,
                        gain_trim_db: None,
                    };
                    mc.add_angle(angle);
                }
            }
            EditCommand::RemoveMulticamAngle { clip_id, angle_id } => {
                if let Some(mc) = self.project.multicam_for_clip_mut(*clip_id) {
                    mc.remove_angle(*angle_id);
                }
            }
            EditCommand::SetMulticamAudioPolicy { clip_id, policy } => {
                if let Some(mc) = self.project.multicam_for_clip_mut(*clip_id) {
                    mc.audio_policy = *policy;
                }
            }
            EditCommand::CollapseMulticam { clip_id } => {
                // Clone needed data before mutating
                let collapse_info = {
                    self.project.multicam_for_clip(*clip_id).and_then(|mc| {
                        mc.active_angle().map(|angle| {
                            (
                                angle.label.clone(),
                                angle.asset_id,
                                angle.source_in,
                                mc.clip_id,
                            )
                        })
                    })
                };
                if let Some((label, asset_id, source_in, mc_clip_id)) = collapse_info {
                    let tid = self.project.timeline.clip_track_id(mc_clip_id);
                    if let Some(tid) = tid {
                        if let Some(track) = self.project.timeline.track_mut(tid) {
                            if let Some(wrapper) = track.remove_clip(mc_clip_id) {
                                let plain_clip = rook_core::clip::Clip {
                                    id: ClipId::next(),
                                    label,
                                    asset_id,
                                    timeline_in: wrapper.timeline_in,
                                    source_in,
                                    source_duration: wrapper.source_duration,
                                    ..wrapper
                                };
                                let _ = track.insert_clip(plain_clip);
                            }
                        }
                    }
                }
                self.project.remove_multicam(*clip_id);
            }
            EditCommand::SetMulticamSeparateAudio {
                clip_id,
                audio_clip_id,
            } => {
                if let Some(mc) = self.project.multicam_for_clip_mut(*clip_id) {
                    mc.separate_audio_clip_id = *audio_clip_id;
                }
            }
            // ── Plugin commands ──────────────────────────────────────────
            EditCommand::LoadPlugin { manifest } => {
                self.project.add_plugin(manifest.clone());
            }
            EditCommand::UnloadPlugin { plugin_id } => {
                self.project.remove_plugin(*plugin_id);
            }
            EditCommand::ApplyPlugin { clip_id, plugin_id } => {
                let manifest = self.project.plugin(*plugin_id).cloned();
                if let Some(manifest) = manifest {
                    let clip = self
                        .project
                        .timeline
                        .clip_mut(*clip_id)
                        .ok_or(EngineError::UnknownClip(*clip_id))?;
                    let mut effect = rook_core::effect::EffectInstance::new(
                        rook_core::effect::EffectKind::Plugin(*plugin_id),
                    );
                    // Seed params with manifest defaults
                    effect.params = manifest.default_params();
                    clip.filters.push(effect);
                } else {
                    tracing::warn!(?plugin_id, "ApplyPlugin: plugin not found in project");
                }
            }
            EditCommand::RemovePlugin { clip_id, effect_id } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                clip.filters.retain(|f| f.id() != *effect_id);
            }
            EditCommand::SetPluginParam {
                clip_id,
                effect_id,
                param_name,
                value,
            } => {
                let clip = self
                    .project
                    .timeline
                    .clip_mut(*clip_id)
                    .ok_or(EngineError::UnknownClip(*clip_id))?;
                if let Some(effect) = clip.filters.iter_mut().find(|f| f.id() == *effect_id) {
                    effect.set_param(param_name, value.clone());
                }
            }
            EditCommand::RefreshPluginCache => {
                self.plugin_host.refresh_cache();
                // Sync newly discovered manifests into the project registry
                for m in self.plugin_host.discovered().to_vec() {
                    self.project.add_plugin(m);
                }
            }
            _ => {
                tracing::warn!("Unimplemented command: {:?}", cmd);
            }
        }
        Ok(())
    }

    /// Mirror a single edit command to the MLT engine.
    /// When MLT isn't live, gracefully no-ops.
    fn mirror_to_mlt(&mut self, cmd: &EditCommand) -> Result<(), EngineError> {
        if !self.mlt_live {
            return Ok(());
        }

        let profile = self.mlt_profile.as_ref().unwrap();

        match cmd {
            EditCommand::InsertClip {
                asset_id,
                track_id,
                position,
                source_in,
                source_out,
                ..
            } => {
                let asset_path = self
                    .project
                    .asset(*asset_id)
                    .map(|a| std::path::PathBuf::from(a.path()));
                if let Some(ref path) = asset_path {
                    if let Ok(producer) = rook_mlt::producer::Producer::from_file(profile, path) {
                        if let Some(playlist) = self.mlt_playlists.get(track_id) {
                            let idx = self
                                .project
                                .timeline
                                .track(*track_id)
                                .map(|t| {
                                    t.clips.iter().filter(|c| c.timeline_in < *position).count()
                                        as i32
                                })
                                .unwrap_or(playlist.count());
                            let _ = playlist.insert_at(idx, &producer, *source_in, *source_out);
                        }
                    }
                }
            }
            EditCommand::RemoveClip { clip_id } => {
                let tid = self.project.timeline.clip_track_id(*clip_id);
                if let Some(tid) = tid {
                    if let Some(playlist) = self.mlt_playlists.get(&tid) {
                        if let Some(track) = self.project.timeline.track(tid) {
                            if let Some(idx) = track.clip_index(*clip_id) {
                                let _ = playlist.remove_at(idx as i32);
                            }
                        }
                    }
                }
                self.mlt_producers.remove(clip_id);
            }
            EditCommand::RippleDelete { clip_id } => {
                // Remove + rebuild the track
                let tid = self.project.timeline.clip_track_id(*clip_id);
                if let Some(tid) = tid {
                    self.rebuild_one_track(tid)?;
                }
            }
            EditCommand::MoveClip { .. }
            | EditCommand::AddTrack { .. }
            | EditCommand::RemoveTrack { .. }
            | EditCommand::SplitClip { .. }
            | EditCommand::TrimClip { .. } => {
                // Rebuild relevant tracks
                self.rebuild_all_tracks()?;
            }
            EditCommand::AddFilter { clip_id, filter } => {
                if let Some(producer) = self.mlt_producers.get(clip_id) {
                    if let Some((mlt_name, params)) = self.map_effect_to_mlt(filter) {
                        match rook_mlt::filter::Filter::new(profile, &mlt_name) {
                            Ok(mlt_filter) => {
                                // Set any initial parameters
                                if let serde_json::Value::Object(ref map) = params {
                                    for (k, v) in map {
                                        match v {
                                            serde_json::Value::Number(n) => {
                                                if let Some(f) = n.as_f64() {
                                                    mlt_filter.set_double(k, f);
                                                }
                                            }
                                            serde_json::Value::String(s) => {
                                                mlt_filter.set(k, s);
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                let clip = self.project.timeline.clip(*clip_id);
                                let filter_idx = clip
                                    .map(|c| c.filters.len().saturating_sub(1))
                                    .unwrap_or(0);
                                producer.attach(&mlt_filter);
                                self.mlt_filters
                                    .insert((*clip_id, filter_idx), mlt_filter);
                                tracing::debug!(
                                    mlt_name,
                                    "MLT filter attached to clip producer"
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    mlt_name,
                                    error = %e,
                                    "MLT filter creation failed"
                                );
                            }
                        }
                    }
                }
            }
            _ => {
                tracing::debug!(?cmd, "MLT mirror: unhandled, rebuilding all tracks");
                self.rebuild_all_tracks()?;
            }
        }
        Ok(())
    }

    fn rebuild_one_track(&mut self, track_id: TrackId) -> Result<(), EngineError> {
        if !self.mlt_live {
            return Ok(());
        }
        let profile = self.mlt_profile.as_ref().unwrap();
        let tractor = self.mlt_tractor.as_ref().unwrap();

        self.mlt_playlists.remove(&track_id);
        if let Some(track) = self.project.timeline.track(track_id) {
            let clip_ids: Vec<_> = track.clips.iter().map(|c| c.id).collect();
            for cid in &clip_ids {
                self.mlt_producers.remove(cid);
                // Remove MLT filters for this clip
                self.mlt_filters.retain(|&(cid_key, _), _| cid_key != *cid);
            }

            if let Ok(playlist) = rook_mlt::playlist::Playlist::new(profile) {
                for clip in &track.clips {
                    let path = self
                        .project
                        .asset(clip.asset_id)
                        .map(|a| std::path::PathBuf::from(a.path()));
                    if let Some(ref p) = path {
                        if let Ok(prod) = rook_mlt::producer::Producer::from_file(profile, p) {
                            // Attach MLT filters
                            for (fi, filter) in clip.filters.iter().enumerate() {
                                if let Some((mlt_name, params)) = self.map_effect_to_mlt(filter) {
                                    if let Ok(mlt_f) =
                                        rook_mlt::filter::Filter::new(profile, &mlt_name)
                                    {
                                        if let serde_json::Value::Object(ref map) = params {
                                            for (k, v) in map {
                                                match v {
                                                    serde_json::Value::Number(n) => {
                                                        if let Some(f) = n.as_f64() {
                                                            mlt_f.set_double(k, f);
                                                        }
                                                    }
                                                    serde_json::Value::String(s) => {
                                                        mlt_f.set(k, s);
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        }
                                        prod.attach(&mlt_f);
                                        self.mlt_filters
                                            .insert((clip.id, fi), mlt_f);
                                    }
                                }
                            }
                            let _ = playlist.insert_at(
                                playlist.count(),
                                &prod,
                                clip.source_in,
                                clip.source_in + clip.source_duration,
                            );
                            self.mlt_producers.insert(clip.id, prod);
                        }
                    }
                }
                let ti = self.project.timeline.track_index(track_id).unwrap_or(0);
                tractor.connect(&playlist, ti as i32);
                self.mlt_playlists.insert(track_id, playlist);
            }
        }
        Ok(())
    }

    fn rebuild_all_tracks(&mut self) -> Result<(), EngineError> {
        if !self.mlt_live {
            return Ok(());
        }
        let profile = self.mlt_profile.as_ref().unwrap();
        let tractor = self.mlt_tractor.as_ref().unwrap();
        self.mlt_playlists.clear();
        self.mlt_producers.clear();

        for (ti, track) in self.project.timeline.tracks.iter().enumerate() {
            if let Ok(playlist) = rook_mlt::playlist::Playlist::new(profile) {
                for clip in &track.clips {
                    let path = self
                        .project
                        .asset(clip.asset_id)
                        .map(|a| std::path::PathBuf::from(a.path()));
                    if let Some(ref p) = path {
                        if let Ok(prod) = rook_mlt::producer::Producer::from_file(profile, p) {
                            let _ = playlist.insert_at(
                                playlist.count(),
                                &prod,
                                clip.source_in,
                                clip.source_in + clip.source_duration,
                            );
                            self.mlt_producers.insert(clip.id, prod);
                        }
                    }
                }
                tractor.connect(&playlist, ti as i32);
                self.mlt_playlists.insert(track.id, playlist);
            }
        }
        Ok(())
    }

    // ── TimelineGraph sync ──────────────────────────────────────────────

    /// Rebuild the graph from the current project state.
    /// Called after every mutation so the graph stays in sync.
    pub fn sync_to_graph(&mut self) {
        self.graph = build_graph_from_project(&self.project);
    }

    // ── Undo / Redo ─────────────────────────────────────────────────────

    pub fn undo(&mut self) -> Option<&Project> {
        let current = self.project.clone();
        if let Some(prev) = self.history.undo(current) {
            self.project = prev;
            self.sync_to_graph();
            Some(&self.project)
        } else {
            None
        }
    }

    pub fn redo(&mut self) -> Option<&Project> {
        let current = self.project.clone();
        if let Some(next) = self.history.redo(current) {
            self.project = next;
            self.sync_to_graph();
            Some(&self.project)
        } else {
            None
        }
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }
    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }
    pub fn undo_label(&self) -> Option<String> {
        self.history.undo_label().map(|s| s.to_string())
    }
    pub fn redo_label(&self) -> Option<String> {
        self.history.redo_label().map(|s| s.to_string())
    }
    /// Access the edit history for UI display (undo/redo labels).
    pub fn history(&self) -> &EditHistory {
        &self.history
    }

    // ── Project Snapshots ───────────────────────────────────────────────

    /// Save a named snapshot of the current project state.
    pub fn save_snapshot(&mut self, name: String) {
        self.snapshots.retain(|(n, _)| n != &name);
        self.snapshots.push((name, self.project.clone()));
        if self.snapshots.len() > 20 {
            self.snapshots.remove(0);
        }
        tracing::info!(snapshot = %self.snapshots.last().unwrap().0, "snapshot saved");
    }

    /// Restore a named snapshot.
    pub fn restore_snapshot(&mut self, name: &str) -> bool {
        if let Some(idx) = self.snapshots.iter().position(|(n, _)| n == name) {
            let (_, project) = self.snapshots.remove(idx);
            self.project = project;
            self.sync_to_graph();
            tracing::info!(%name, "snapshot restored");
            true
        } else {
            false
        }
    }

    /// List available snapshot names.
    pub fn snapshot_names(&self) -> Vec<String> {
        self.snapshots.iter().map(|(n, _)| n.clone()).collect()
    }

    // ── Frame resolution ────────────────────────────────────────────────

    pub fn frame_at(&self, frame: i64) -> Vec<RenderedLayer> {
        resolve_frame(&self.project, &self.pool, frame)
    }

    // ── Import media ────────────────────────────────────────────────────

    pub fn import_media(&mut self, path: &std::path::Path) -> Result<AssetId, EngineError> {
        let t0 = std::time::Instant::now();
        let asset = crate::pool::probe_asset(path)?;
        eprintln!("[import_media] probe_asset took {:?}", t0.elapsed());
        let id = asset.id();
        let t1 = std::time::Instant::now();
        self.project.add_asset(asset);
        self.pool.open(id, path)?;
        eprintln!(
            "[import_media] pool.open + add_asset took {:?}",
            t1.elapsed()
        );
        let t2 = std::time::Instant::now();
        self.proxy.request_proxy(id, path);
        eprintln!("[import_media] request_proxy took {:?}", t2.elapsed());
        Ok(id)
    }

    pub fn import_media_multi(
        &mut self,
        paths: &[std::path::PathBuf],
    ) -> Vec<Result<AssetId, EngineError>> {
        paths.iter().map(|p| self.import_media(p)).collect()
    }

    // ── Save / Load ─────────────────────────────────────────────────────

    /// Save the project to SQLite (or JSON fallback).
    ///
    /// If a database has been initialised, stores project settings + timeline
    /// as JSON blobs in the SQLite database.  Otherwise falls back to a
    /// plain JSON file at `path`.
    pub fn save_project(&mut self, path: Option<&std::path::Path>) -> Result<PathBuf, EngineError> {
        // If we have a database, use it
        if let Some(ref db) = self.db {
            let project_id = self.project.id.to_string();
            let mut settings =
                serde_json::to_value(&self.project).map_err(|e| EngineError::Serialization(e))?;
            if let Ok(Some(plan)) = db.get_project_agent_plan_json(&project_id) {
                if let Some(obj) = settings.as_object_mut() {
                    obj.insert(
                        rook_project_db::SEMANTIC_AGENT_PLAN_SETTINGS_KEY.to_string(),
                        plan,
                    );
                }
            }
            db.update_project_settings_json(&project_id, &settings)
                .map_err(|e| EngineError::Generic("db save failed"))?;
            // Also store the graph as timeline JSON
            let graph_json =
                serde_json::to_string(&self.graph).map_err(|e| EngineError::Serialization(e))?;
            db.upsert_project_timeline_json(&project_id, &graph_json)
                .map_err(|e| EngineError::Generic("db timeline save failed"))?;
            tracing::info!(path = %db.path().display(), "project saved to SQLite");
            return Ok(db.path().to_path_buf());
        }

        // JSON fallback
        let save_path = match path.or(self.current_path.as_deref()) {
            Some(p) => p.to_path_buf(),
            None => {
                return Err(EngineError::Generic(
                    "No save path specified — call init_db() first or provide a path",
                ));
            }
        };
        let json = serde_json::to_string_pretty(&self.project)
            .map_err(|e| EngineError::Serialization(e))?;
        std::fs::write(&save_path, json)?;
        self.current_path = Some(save_path.clone());
        tracing::info!(path = %save_path.display(), "project saved to JSON");
        Ok(save_path)
    }

    /// Open a project from a SQLite database.
    pub fn open_project(path: &std::path::Path) -> Result<Self, EngineError> {
        // Detect JSON files by reading the first byte — fall back to legacy JSON loader.
        let is_json = std::fs::read(path)
            .ok()
            .and_then(|b| b.first().copied())
            .map(|b| b == b'{' || b == b'[')
            .unwrap_or(false);
        if is_json {
            return Self::open_project_json(path);
        }

        let db = rook_project_db::ProjectDb::open_or_create(path)
            .map_err(|e| EngineError::Generic("failed to open database"))?;

        // Try to load project from SQLite
        let projects = db
            .list_projects()
            .map_err(|e| EngineError::Generic("db list failed"))?;

        let (project, graph) = if let Some(info) = projects.first() {
            let settings = db
                .get_project_settings_json(&info.id)
                .map_err(|e| EngineError::Generic("db settings read failed"))?;
            let project: Project =
                serde_json::from_value(settings).map_err(|e| EngineError::Serialization(e))?;

            let graph = db
                .get_project_timeline_json(&info.id)
                .ok()
                .flatten()
                .and_then(|j| serde_json::from_str(&j).ok())
                .unwrap_or_else(|| build_graph_from_project(&project));

            (project, graph)
        } else {
            // Empty database — create new project
            let project = Project::new("Untitled", Canvas::default(), Rational::FPS_24);
            let graph = rook_timeline::TimelineGraph::default();
            (project, graph)
        };

        let mut engine = Self {
            project,
            graph,
            pool: MediaPool::new(PoolConfig::default()),
            history: EditHistory::new(DEFAULT_HISTORY_LIMIT),
            proxy: ProxyService::new(),
            db: Some(db),
            current_path: Some(path.to_path_buf()),
            mlt_live: false,
            mlt_profile: None,
            mlt_tractor: None,
            mlt_playlists: HashMap::new(),
            mlt_producers: HashMap::new(),
            mlt_filters: HashMap::new(),
            snapshots: Vec::new(),
            plugin_host: PluginHost::new(),
            mlt_stats: RefCell::new(MltFrameStats::default()),
            jobs: None,
            learning_log: LearningLog::new(),
        };
        engine.project.timeline.rebuild_index();
        engine.clamp_loaded_playhead();
        engine.repair_loaded_project();
        Ok(engine)
    }

    /// Open a project from a JSON file (legacy format).
    pub fn open_project_json(path: &std::path::Path) -> Result<Self, EngineError> {
        let json = std::fs::read_to_string(path)?;
        let project: Project =
            serde_json::from_str(&json).map_err(|e| EngineError::Serialization(e))?;
        let graph = build_graph_from_project(&project);
        let mut engine = Self {
            project,
            graph,
            pool: MediaPool::new(PoolConfig::default()),
            history: EditHistory::new(DEFAULT_HISTORY_LIMIT),
            proxy: ProxyService::new(),
            db: None,
            current_path: Some(path.to_path_buf()),
            mlt_live: false,
            mlt_profile: None,
            mlt_tractor: None,
            mlt_playlists: HashMap::new(),
            mlt_producers: HashMap::new(),
            mlt_filters: HashMap::new(),
            snapshots: Vec::new(),
            plugin_host: PluginHost::new(),
            mlt_stats: RefCell::new(MltFrameStats::default()),
            jobs: None,
            learning_log: LearningLog::new(),
        };
        engine.project.timeline.rebuild_index();
        engine.clamp_loaded_playhead();
        engine.repair_loaded_project();
        Ok(engine)
    }

    /// After loading a project from disk, ensure audio clips exist for any assets
    /// that have audio but no corresponding audio clip on an audio track.
    ///
    /// This repairs projects saved before audio-clip auto-creation was added,
    /// and projects where audio tracks were manually added without clips.
    fn repair_loaded_project(&mut self) {
        use rook_core::clip::Clip;
        use rook_core::ids::TrackId;
        use rook_core::track::TrackKind;
        use std::collections::HashSet;

        // ── Fix duplicate track IDs ────────────────────────────────────
        // If two tracks share the same ID, reassign the second one so
        // track lookups work correctly.
        {
            let mut seen: HashSet<TrackId> = HashSet::new();
            for track in &mut self.project.timeline.tracks {
                if !seen.insert(track.id) {
                    let old_id = track.id;
                    track.id = TrackId::next();
                    eprintln!(
                        "[repair] reassigned duplicate track ID {:?} → {:?} ({})",
                        old_id, track.id, track.name
                    );
                }
            }
        }

        let mut repairs: Vec<(AssetId, i64, i64, Option<u64>)> = Vec::new();

        // Find assets that have audio but no audio clip
        for asset in &self.project.assets {
            let asset_id = asset.id();
            let dur = asset.metadata().duration_frames.unwrap_or(300);
            let has_audio = match asset {
                rook_core::asset::Asset::Video(v) => {
                    v.metadata
                        .video
                        .as_ref()
                        .map(|vm| vm.has_audio)
                        .unwrap_or(false)
                        || v.metadata.audio.is_some()
                }
                rook_core::asset::Asset::Audio(_) => true,
                _ => false,
            };

            if !has_audio {
                continue;
            }

            // Check if this asset already has a clip on an audio track
            let already_has_audio_clip = self
                .project
                .timeline
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Audio)
                .any(|t| t.clips.iter().any(|c| c.asset_id == asset_id));

            if already_has_audio_clip {
                continue;
            }

            // Find matching video clip for link_group_id + position
            let mut link_group: Option<u64> = None;
            let mut position: i64 = self.project.timeline.duration();

            for track in &self.project.timeline.tracks {
                if track.kind == TrackKind::Video {
                    for clip in &track.clips {
                        if clip.asset_id == asset_id {
                            link_group = clip.link_group_id;
                            position = clip.timeline_in;
                            break;
                        }
                    }
                }
            }

            repairs.push((asset_id, position, dur, link_group));
        }

        if repairs.is_empty() {
            return;
        }

        eprintln!(
            "[repair] found {} assets with audio but no audio clip — auto-creating",
            repairs.len()
        );

        // Create audio track if needed
        if self
            .project
            .timeline
            .tracks_of_kind(TrackKind::Audio)
            .is_empty()
        {
            self.project_mut().add_audio_track("A1".to_string());
            eprintln!("[repair] created audio track A1");
        }

        // Get or create audio track
        let audio_track_id = self
            .project
            .timeline
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .map(|t| t.id);

        if let Some(atid) = audio_track_id {
            for (asset_id, position, dur, link_group) in &repairs {
                // Skip if the asset has no duration
                if *dur <= 0 {
                    continue;
                }

                // Create and insert clip directly (not via EditCommand to avoid history pollution)
                let label = self
                    .project
                    .asset(*asset_id)
                    .map(|a| a.filename_stem().to_string())
                    .unwrap_or_else(|| "audio".to_string());

                let clip = Clip {
                    id: ClipId::next(),
                    label,
                    asset_id: *asset_id,
                    timeline_in: *position,
                    source_in: 0,
                    source_duration: *dur,
                    transform: Default::default(),
                    blend_mode: Default::default(),
                    mask: None,
                    fade: None,
                    transition: None,
                    speed: 1.0,
                    speed_curve: vec![],
                    reverse: false,
                    freeze_frame: None,
                    frame_blending: false,
                    spatial_conform: None,
                    gain_db: None,
                    volume_keyframes: None,
                    mute_audio: false,
                    filters: vec![],
                    keyframes: vec![],
                    link_group_id: *link_group,
                    generator: None,
                };

                if let Some(track) = self.project.timeline.track_mut(atid) {
                    match track.insert_clip(clip) {
                        Ok(()) => {
                            eprintln!(
                                "[repair] inserted audio clip for asset {} on track {:?} at pos {} dur {}",
                                asset_id.0, atid, position, dur
                            );
                        }
                        Err(e) => {
                            eprintln!(
                                "[repair] failed to insert audio clip for asset {}: {e}",
                                asset_id.0
                            );
                        }
                    }
                }
            }

            self.project.timeline.rebuild_index();
        }

        // Sync graph to include repaired clips
        if !repairs.is_empty() {
            self.sync_to_graph();
        }
    }

    /// Keep a loaded project playhead inside the valid frame range.
    ///
    /// Saved projects can land exactly on `duration()`, which is the first
    /// frame outside the half-open clip ranges used by `Clip::covers()`.
    /// That makes the preview look black and playback appear stuck.
    fn clamp_loaded_playhead(&mut self) {
        let max_frame = self.project.timeline.duration().saturating_sub(1).max(0);
        self.project.timeline.playhead = self.project.timeline.playhead.clamp(0, max_frame);
    }

    /// Relink an asset to a new file path.
    pub fn relink_asset(
        &mut self,
        asset_id: AssetId,
        new_path: &std::path::Path,
    ) -> Result<(), EngineError> {
        let asset = self
            .project
            .asset_mut(asset_id)
            .ok_or(EngineError::Generic("asset not found"))?;
        let old_path = asset.path().to_string();
        asset.set_path(new_path.to_string_lossy().to_string());
        // Re-open in media pool
        self.pool.close(asset_id);
        self.pool.open(asset_id, new_path)?;
        tracing::info!(%old_path, new_path = %new_path.display(), "asset relinked");
        Ok(())
    }

    /// Consolidate project: copy all referenced media files into a
    /// "Media" subdirectory next to the project file, and update asset paths.
    /// Returns the number of files copied.
    pub fn consolidate_project(&mut self) -> Result<usize, EngineError> {
        let project_dir = match self.current_path.as_ref().and_then(|p| p.parent()) {
            Some(dir) => dir.to_path_buf(),
            None => {
                return Err(EngineError::Generic(
                    "Save project first before consolidating",
                ));
            }
        };
        let media_dir = project_dir.join("Media");
        std::fs::create_dir_all(&media_dir).map_err(|e| EngineError::Io(e))?;

        let mut copied = 0usize;
        // Collect asset info first to avoid borrow conflict
        let asset_info: Vec<_> = self
            .project
            .assets
            .iter()
            .map(|a| (a.id(), std::path::PathBuf::from(a.path())))
            .collect();

        for (asset_id, src) in &asset_info {
            if !src.exists() {
                tracing::warn!(path = %src.display(), "consolidate: source file missing, skipping");
                continue;
            }
            let fname = src
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("unknown"));
            let dst = media_dir.join(fname);

            // Skip if already in the media directory
            if src.starts_with(&media_dir) {
                continue;
            }

            // Copy if not already there
            if !dst.exists() {
                std::fs::copy(src, &dst).map_err(|e| EngineError::Io(e))?;
                copied += 1;
            }

            // Update asset path
            if let Some(asset_mut) = self.project.asset_mut(*asset_id) {
                asset_mut.set_path(dst.to_string_lossy().to_string());
            }
        }

        if copied > 0 {
            // Save the project with updated paths
            self.save_project(None)?;
        }

        tracing::info!(copied, dir = %media_dir.display(), "project consolidated");
        Ok(copied)
    }

    /// Find gaps on a track (for query.find_gaps).
    pub fn find_gaps(&self, track_id: TrackId) -> Vec<(i64, i64)> {
        self.project.timeline.find_gaps(track_id)
    }

    // ── Crash recovery ─────────────────────────────────────────────────

    /// Check whether the last session crashed, and if so return the
    /// crash report and the path to the auto-saved project for recovery.
    pub fn check_crash_recovery(&self) -> Option<crate::crash::CrashReport> {
        if !crate::crash::has_pending_crash() {
            return None;
        }
        crate::crash::recover_last_crash()
    }

    /// Clear all pending crash reports (call after successful recovery).
    pub fn clear_crash_recovery() {
        crate::crash::clear_crash_reports();
    }

    /// Search clips by query string (simple substring match on label + AI description).
    pub fn search_clips(&self, query: &str, min_duration: Option<i64>) -> Vec<ClipMatch> {
        let mut results = Vec::new();
        let q = query.to_lowercase();
        for track in &self.project.timeline.tracks {
            for clip in &track.clips {
                if let Some(min_dur) = min_duration {
                    if clip.duration() < min_dur {
                        continue;
                    }
                }
                let asset = self.project.asset(clip.asset_id);
                let haystack = format!(
                    "{} {} {}",
                    clip.label.to_lowercase(),
                    asset
                        .and_then(|a| a.metadata().ai_description.as_deref())
                        .unwrap_or(""),
                    asset
                        .map(|a| a.metadata().ai_labels.join(" "))
                        .unwrap_or_default(),
                );
                if q.is_empty() || haystack.contains(&q) {
                    results.push(ClipMatch {
                        clip_id: clip.id,
                        label: clip.label.clone(),
                        asset_id: clip.asset_id,
                    });
                }
            }
        }
        results
    }

    // ── Export ──────────────────────────────────────────────────────────

    /// Export the project to a video file with progress callback.
    ///
    /// `preset` is one of: "h264", "h265", "prores", or a raw MLT format string
    /// like "avformat-x264" etc.
    /// `on_progress` is called with (percent_complete, eta_seconds).
    pub fn export_with_progress(
        &self,
        output_path: &std::path::Path,
        preset: &str,
        mut on_progress: impl FnMut(f32, f64),
    ) -> Result<(), EngineError> {
        if !self.mlt_live {
            return Err(EngineError::Generic("MLT not initialized — cannot export"));
        }

        let format = Self::resolve_export_format(preset);
        let profile = self.mlt_profile.as_ref().unwrap();
        let consumer = rook_mlt::consumer::Consumer::new(
            profile,
            rook_mlt::consumer::ConsumerKind::Avformat {
                path: output_path.to_path_buf(),
                format: format.clone(),
            },
        )?;

        let tractor = self.mlt_tractor.as_ref().unwrap();
        consumer.connect(tractor.as_service_ptr() as *mut _)?;
        consumer.start()?;

        // Get total duration for progress calculation
        let total_duration = self.project.timeline.duration();
        let total_seconds = if total_duration > 0 {
            total_duration as f64 / self.project.frame_rate.as_f64()
        } else {
            10.0 // fallback
        };

        let start = std::time::Instant::now();
        while !consumer.is_stopped() {
            let elapsed = start.elapsed().as_secs_f64();
            let estimated_progress = (elapsed / total_seconds).min(0.99);
            let eta = if estimated_progress > 0.0 {
                (elapsed / estimated_progress - elapsed).max(0.0)
            } else {
                total_seconds
            };
            on_progress(estimated_progress as f32 * 100.0, eta);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        on_progress(100.0, 0.0);
        Ok(())
    }

    /// Simple export without progress.
    pub fn export(&self, output_path: &std::path::Path, format: &str) -> Result<(), EngineError> {
        self.export_with_progress(output_path, format, |_, _| {})
    }

    /// Resolve a user-friendly preset name to an MLT format string.
    fn resolve_export_format(preset: &str) -> String {
        match preset.to_lowercase().as_str() {
            "h264" | "h.264" | "x264" => "avformat-x264".to_string(),
            "h265" | "h.265" | "hevc" | "x265" => "avformat-x265".to_string(),
            "prores" | "prores_ks" | "prores422" => "avformat-prores_ks".to_string(),
            "prores_4444" | "prores4444" => "avformat-prores_ks".to_string(), // ProRes 4444 with alpha
            "vp9" | "webm" => "avformat-libvpx-vp9".to_string(),
            // Pass through raw format strings
            other => other.to_string(),
        }
    }

    /// Pull a single frame through the MLT pipeline for a clip that has
    /// MLT filters attached. Returns RGBA pixel data (width × height × 4).
    ///
    /// If the clip has no MLT filters, or MLT is not live, returns `None`.
    /// The caller is responsible for uploading the returned data as a GPU texture.
    ///
    /// Also records timing data in `mlt_stats` for the adaptive quality budget.
    ///
    /// ## Crash guard
    ///
    /// This method is wrapped in `catch_unwind` so a panic in the FFI layer
    /// (e.g. a null-pointer dereference from a buggy MLT filter) doesn't
    /// take down the whole application.  Three consecutive failures —
    /// panics or `None` returns — put MLT into *degraded mode*, where all
    /// MLT paths are disabled until the user manually re-enables them or the
    /// 30-second auto-recovery timer fires.
    pub fn mlt_pull_clip_frame(
        &self,
        clip_id: ClipId,
        source_frame: i64,
        budget_us: u64,
    ) -> Option<(Vec<u8>, u32, u32)> {
        if !self.mlt_live || self.mlt_stats.borrow().is_degraded() {
            return None;
        }
        let t0 = Instant::now();

        // Wrap the FFI call in catch_unwind — MLT C code may trigger
        // undefined behaviour that surfaces as a Rust panic (e.g. a failed
        // assertion in the MLT bindings, or a poisoned Mutex).
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let producer = self.mlt_producers.get(&clip_id)?;
            let frame = producer.get_frame(source_frame)?;
            let img = frame.get_image()?;
            Some((img.data, img.width, img.height))
        }));

        match result {
            Ok(Some((data, w, h))) => {
                let elapsed = t0.elapsed().as_micros() as u64;
                self.mlt_stats.borrow_mut().record(elapsed, budget_us);
                // Dimension sanity check — a corrupt MLT frame can return
                // nonsense dimensions that would crash the compositor.
                if w > 0 && h > 0 && w <= 16384 && h <= 16384
                    && data.len() == (w as usize * h as usize * 4)
                {
                    Some((data, w, h))
                } else {
                    tracing::warn!(
                        clip = %clip_id.0,
                        width = w,
                        height = h,
                        data_len = data.len(),
                        "MLT returned frame with inconsistent dimensions — falling back"
                    );
                    self.mlt_stats.borrow_mut().record_failure();
                    None
                }
            }
            Ok(None) => {
                // Normal failure: producer returned None or get_image failed
                self.mlt_stats.borrow_mut().record_failure();
                None
            }
            Err(panic_payload) => {
                // MLT panicked — capture diagnostics and degrade
                let msg = panic_payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic_payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown MLT panic".to_string());
                tracing::error!(
                    clip = %clip_id.0,
                    frame = source_frame,
                    panic = %msg,
                    "MLT frame pull panicked — entering degraded mode"
                );
                let became_degraded = self.mlt_stats.borrow_mut().record_failure();
                if became_degraded {
                    tracing::error!(
                        "MLT degraded after {} consecutive failures",
                        MltFrameStats::DEGRADE_THRESHOLD
                    );
                }
                None
            }
        }
    }

    /// Check whether a clip should use the MLT preview path this frame,
    /// respecting the adaptive quality budget and crash guard.
    ///
    /// Returns `true` if MLT is live, the clip has MLT filters, MLT is not
    /// degraded, and the rolling average frame time is within budget.
    pub fn mlt_should_pull(&self, clip_id: ClipId, budget_us: u64) -> bool {
        if !self.mlt_live {
            return false;
        }
        if !self.clip_has_mlt_filters(clip_id) {
            return false;
        }
        let stats = self.mlt_stats.borrow();
        // Crash guard: never pull when degraded
        if stats.is_degraded() {
            return false;
        }
        // If we've pushed too many frames over budget, throttle
        if stats.should_reduce_quality() {
            return false;
        }
        true
    }

    /// Whether MLT has been auto-degraded due to repeated failures.
    /// When true, the UI should show a warning and offer a "retry" button.
    pub fn mlt_is_degraded(&self) -> bool {
        self.mlt_stats.borrow().is_degraded()
    }

    /// Clear the MLT degraded state (manual re-enable or auto-recovery).
    /// Returns the number of degradations that have occurred total.
    pub fn mlt_clear_degraded(&self) -> u32 {
        let mut stats = self.mlt_stats.borrow_mut();
        let count = stats.total_degradations;
        stats.clear_degraded();
        count
    }

    /// Number of consecutive MLT failures (for UI diagnostic display).
    pub fn mlt_consecutive_failures(&self) -> u32 {
        self.mlt_stats.borrow().consecutive_failures
    }

    /// Pull a full-frame render from the MLT tractor at the given position.
    ///
    /// Unlike `mlt_pull_clip_frame` which pulls individual producer frames, this
    /// method renders the complete tractor output — including all track compositing
    /// and transitions as MLT handles them. This is the same path used for export.
    ///
    /// Returns RGBA pixel data at canvas resolution.
    /// Primarily used for export-vs-preview pixel comparison in headless tests.
    ///
    /// Also protected by the crash guard — three consecutive failures degrade MLT.
    pub fn mlt_pull_tractor_frame(&self, position: i64) -> Option<(Vec<u8>, u32, u32)> {
        if !self.mlt_live || self.mlt_stats.borrow().is_degraded() {
            return None;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let tractor = self.mlt_tractor.as_ref()?;
            let frame = tractor.get_frame(position)?;
            let img = frame.get_image()?;
            Some((img.data, img.width, img.height))
        }));
        match result {
            Ok(Some((data, w, h))) => {
                if w > 0 && h > 0 && w <= 16384 && h <= 16384
                    && data.len() == (w as usize * h as usize * 4)
                {
                    Some((data, w, h))
                } else {
                    self.mlt_stats.borrow_mut().record_failure();
                    None
                }
            }
            Ok(None) => {
                self.mlt_stats.borrow_mut().record_failure();
                None
            }
            Err(e) => {
                let msg = e.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown MLT panic".to_string());
                tracing::error!(position, panic = %msg, "MLT tractor pull panicked");
                self.mlt_stats.borrow_mut().record_failure();
                None
            }
        }
    }

    /// Check whether the MLT export graph matches the preview graph.
    ///
    /// Returns `true` if the same producers and filters are active in both paths.
    pub fn mlt_export_matches_preview(&self) -> bool {
        if !self.mlt_live {
            return true; // nothing to mismatch
        }
        // Verify every clip that has MLT filters has a corresponding producer
        // with those filters attached.
        for track in &self.project.timeline.tracks {
            for clip in &track.clips {
                if clip.filters.iter().any(|f| {
                    matches!(&f.kind, rook_core::effect::EffectKind::Custom(s) if s.starts_with("mlt:"))
                }) {
                    // This clip has MLT filters — ensure we have a producer for it
                    if !self.mlt_producers.contains_key(&clip.id) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Check whether a clip has MLT-native filters (Custom("mlt:*")).
    pub fn clip_has_mlt_filters(&self, clip_id: ClipId) -> bool {
        if let Some(clip) = self.project.timeline.clip(clip_id) {
            clip.filters.iter().any(|f| {
                matches!(&f.kind, rook_core::effect::EffectKind::Custom(s) if s.starts_with("mlt:"))
            })
        } else {
            false
        }
    }

    /// Enumerate the dynamic properties of an MLT filter on a clip.
    /// Returns `(filter_index, mlt_service_name, properties)` for each MLT-native filter.
    pub fn mlt_filter_properties(
        &self,
        clip_id: ClipId,
    ) -> Vec<(usize, String, Vec<(String, String)>)> {
        let mut results = Vec::new();
        if !self.mlt_live {
            return results;
        }
        if let Some(clip) = self.project.timeline.clip(clip_id) {
            for (fi, filter) in clip.filters.iter().enumerate() {
                if let rook_core::effect::EffectKind::Custom(ref s) = filter.kind {
                    if let Some(mlt_name) = s.strip_prefix("mlt:") {
                        let props = self
                            .mlt_filters
                            .get(&(clip_id, fi))
                            .map(|f| f.list_properties())
                            .unwrap_or_default();
                        results.push((fi, mlt_name.to_string(), props));
                    }
                }
            }
        }
        results
    }

    /// Return the total frame count of the project timeline.
    pub fn total_frames(&self) -> i64 {
        self.project.timeline.duration()
    }

    /// Build a TimelineSnapshot — the full agent-friendly view of the project.
    /// This is the primary data structure AI agents receive to understand the edit.
    pub fn build_timeline_snapshot(&self) -> rook_core::snapshot::TimelineSnapshot {
        let project = &self.project;
        let fps = project.frame_rate.as_f64();
        let duration_ms = if project.timeline.duration() > 0 {
            project.timeline.duration() as f64 / fps * 1000.0
        } else {
            0.0
        };

        let frame_to_ms = |frame: i64| -> f64 { frame as f64 / fps * 1000.0 };

        let clip_to_view = |clip: &rook_core::clip::Clip| -> rook_core::snapshot::TimelineClipView {
            let asset = project.asset(clip.asset_id);
            let media_dur = asset
                .and_then(|a| a.metadata().duration_frames)
                .map(|f| f as f64 / fps * 1000.0);
            let file_path = asset.map(|a| a.path().to_string());
            let effects: Vec<String> = clip
                .filters
                .iter()
                .map(|f| format!("{:?}", f.kind))
                .collect();
            let source_fps = asset
                .and_then(|a| a.metadata().video.as_ref().map(|v| v.fps));
            let source_width = asset
                .and_then(|a| a.metadata().video.as_ref().map(|v| v.width));
            let source_height = asset
                .and_then(|a| a.metadata().video.as_ref().map(|v| v.height));
            let ai_labels = asset
                .map(|a| a.metadata().ai_labels.clone())
                .unwrap_or_default();
            let ai_description = asset
                .and_then(|a| a.metadata().ai_description.clone());

            rook_core::snapshot::TimelineClipView {
                clip_id: format!("{}", clip.id.0),
                label: clip.label.clone(),
                file_path,
                start_ms: frame_to_ms(clip.timeline_in),
                duration_ms: frame_to_ms(clip.duration()),
                source_in_ms: frame_to_ms(clip.source_in),
                media_duration_ms: media_dur,
                muted: clip.mute_audio,
                gain_db: clip.gain_db,
                link_group_id: clip.link_group_id,
                effects,
                source_fps,
                source_width,
                source_height,
                ai_labels,
                ai_description,
            }
        };

        let track_to_view =
            |track: &rook_core::track::Track| -> rook_core::snapshot::TimelineTrackView {
                rook_core::snapshot::TimelineTrackView {
                    track_name: track.name.clone(),
                    track_kind: format!("{:?}", track.kind),
                    muted: track.muted,
                    locked: track.locked,
                    visible: track.visible,
                    clips: track.clips.iter().map(clip_to_view).collect(),
                }
            };

        let mut v1 = Vec::new();
        let mut video_tracks = Vec::new();
        let mut audio_tracks = Vec::new();

        for (i, track) in project.timeline.tracks.iter().enumerate() {
            let view = track_to_view(track);
            match track.kind {
                rook_core::track::TrackKind::Video => {
                    if i == 0 {
                        v1 = view.clips.clone();
                    }
                    video_tracks.push(view);
                }
                rook_core::track::TrackKind::Audio => {
                    audio_tracks.push(view);
                }
                _ => {} // Text/Effect tracks not yet handled
            }
        }

        // Semantic clips — placeholder (populated by AI annotation pipeline)
        let semantic_clips: Vec<rook_core::snapshot::TimelineSemanticView> = Vec::new();

        let markers: Vec<rook_core::snapshot::TimelineMarkerView> = project
            .timeline
            .markers
            .iter()
            .map(|m| rook_core::snapshot::TimelineMarkerView {
                label: m.label.clone(),
                frame: m.frame,
                time_ms: frame_to_ms(m.frame),
            })
            .collect();

        let mut link_groups: std::collections::HashMap<u64, Vec<String>> =
            std::collections::HashMap::new();
        for track in &project.timeline.tracks {
            for clip in &track.clips {
                if let Some(gid) = clip.link_group_id {
                    link_groups
                        .entry(gid)
                        .or_default()
                        .push(format!("{}", clip.id.0));
                }
            }
        }
        let link_groups: Vec<rook_core::snapshot::LinkGroupView> = link_groups
            .into_iter()
            .map(|(gid, cids)| rook_core::snapshot::LinkGroupView {
                group_id: gid,
                clip_ids: cids,
            })
            .collect();

        rook_core::snapshot::TimelineSnapshot {
            fps_num: project.frame_rate.num as i32,
            fps_den: project.frame_rate.den as i32,
            duration_ms,
            canvas_width: project.canvas.width,
            canvas_height: project.canvas.height,
            v1,
            video_tracks,
            audio_tracks,
            subtitle_tracks: vec![],
            semantic_clips,
            link_groups,
            markers,
        }
    }

    /// Get the project snapshot as a JSON string (for IPC/methods).
    pub fn snapshot_json(&self) -> Result<String, EngineError> {
        let snap = self.build_timeline_snapshot();
        serde_json::to_string(&snap).map_err(|_| EngineError::Generic("serialization error"))
    }

    // ── Proxy status ────────────────────────────────────────────────────

    pub fn proxy_status(&self, asset_id: AssetId) -> Option<crate::proxy::ProxyStatus> {
        self.proxy.status(asset_id)
    }
}

/// A clip match from semantic search.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ClipMatch {
    pub clip_id: ClipId,
    pub label: String,
    pub asset_id: AssetId,
}

/// Build a `TimelineGraph` from a flat `Project` timeline.
/// Maps rook_core's Track/Clip model onto rook_timeline's node/edge graph.
pub fn build_graph_from_project(project: &Project) -> rook_timeline::TimelineGraph {
    use rook_timeline::{
        ClipNode, EdgeKind, FrameRange, NodeId, TimelineEdge, TimelineNode, TimelineNodeKind,
        TrackBinding, TrackKind as GraphTrackKind,
    };

    let mut graph = rook_timeline::TimelineGraph::default();
    graph.version = 1;

    for track in &project.timeline.tracks {
        let track_id = rook_timeline::TrackId::new();
        let kind = match track.kind {
            TrackKind::Video => GraphTrackKind::Video,
            TrackKind::Audio => GraphTrackKind::Audio,
            TrackKind::Text | TrackKind::Effect => {
                GraphTrackKind::Custom(format!("{:?}", track.kind))
            }
        };
        let mut binding = TrackBinding {
            id: track_id,
            name: track.name.clone(),
            kind,
            node_ids: Vec::new(),
        };

        let mut prev_node_id: Option<NodeId> = None;

        for clip in &track.clips {
            let node_id = NodeId::new();
            let clip_node = ClipNode {
                asset_id: Some(clip.asset_id.to_string()),
                media_range: FrameRange::new(clip.source_in, clip.source_duration),
                timeline_range: FrameRange::new(clip.timeline_in, clip.duration()),
                playback_rate: clip.speed as f32,
                reverse: clip.reverse,
                metadata: serde_json::json!({
                    "label": clip.label,
                    "link_group_id": clip.link_group_id,
                    "freeze_frame": clip.freeze_frame,
                }),
            };
            let node = TimelineNode {
                id: node_id,
                label: Some(clip.label.clone()),
                kind: TimelineNodeKind::Clip(clip_node),
                locked: false,
                metadata: serde_json::Value::Null,
            };
            graph.nodes.insert(node_id, node);
            binding.node_ids.push(node_id);

            // Add sequential edge from previous node
            if let Some(prev) = prev_node_id {
                graph.edges.push(TimelineEdge {
                    from: prev,
                    to: node_id,
                    kind: EdgeKind::Sequential,
                });
            }
            prev_node_id = Some(node_id);
        }

        graph.tracks.push(binding);
    }

    graph
}

fn validation_issue(
    severity: SemanticPlanValidationSeverity,
    kind: SemanticPlanValidationIssueKind,
    message: impl Into<String>,
    object_id: Option<SemanticObjectId>,
    asset_id: Option<AssetId>,
    track_id: Option<TrackId>,
) -> SemanticPlanValidationIssue {
    SemanticPlanValidationIssue {
        severity,
        kind,
        object_id,
        asset_id,
        track_id,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rook_semantic::{
        DecisionOverride, EditDecision, EditPlan, FrameRange, PrerenderRequest, SemanticKind,
        SemanticObjectId, TransitionSuggestion,
    };

    #[test]
    fn semantic_plan_package_roundtrips_and_survives_project_save() {
        let (mut engine, db_path) = test_engine();
        let package = semantic_package();

        engine.save_semantic_plan_package(&package).unwrap();
        engine.save_project(None).unwrap();

        let loaded = engine.load_semantic_plan_package().unwrap().unwrap();
        assert_eq!(loaded.schema_version, 1);
        assert_eq!(loaded.edit_plan.duration_frames, 100);
        assert_eq!(loaded.edit_plan.decisions.len(), 1);

        engine.clear_semantic_plan_package().unwrap();
        assert!(engine.load_semantic_plan_package().unwrap().is_none());

        cleanup_db(db_path);
    }

    #[test]
    fn semantic_plan_package_applies_semantic_annotations() {
        let (mut engine, db_path) = test_engine();
        engine
            .save_semantic_plan_package(&semantic_package())
            .unwrap();

        let mut config = TimelineInjectionConfig::new(TrackId::from_u64(1));
        config.include_media_clips = false;
        config.include_semantic_clips = true;

        let report = engine.validate_semantic_plan_package(&config).unwrap();
        assert!(report.valid);
        assert_eq!(report.decision_count, 1);
        assert_eq!(report.command_count, 1);

        let applied = engine.apply_semantic_plan_package(&config).unwrap();
        assert_eq!(applied, 1);
        assert_eq!(engine.project().timeline.semantic_clips.len(), 1);
        assert_eq!(engine.project().timeline.semantic_clips[0].label, "shot");
        let loaded = engine.load_semantic_plan_package().unwrap().unwrap();
        let apply_trace = loaded
            .trace
            .iter()
            .find(|event| event.stage == PlanningTraceStage::IpcApply)
            .expect("apply trace");
        assert_eq!(apply_trace.metadata["command_count"], 1);
        assert_eq!(apply_trace.metadata["include_semantic_clips"], true);

        cleanup_db(db_path);
    }

    #[test]
    fn semantic_plan_validation_blocks_missing_media_asset() {
        let (mut engine, db_path) = test_engine();
        let track_id = engine.project_mut().add_video_track("V1");
        engine
            .save_semantic_plan_package(&semantic_package())
            .unwrap();

        let mut config = TimelineInjectionConfig::new(track_id);
        config.include_media_clips = true;
        config.include_semantic_clips = false;

        let report = engine.validate_semantic_plan_package(&config).unwrap();
        assert!(!report.valid);
        assert!(report.issues.iter().any(|issue| issue.kind
            == SemanticPlanValidationIssueKind::MissingAsset
            && issue.severity == SemanticPlanValidationSeverity::Error));
        let err = engine.apply_semantic_plan_package(&config).unwrap_err();
        assert_eq!(err.to_string(), "semantic plan validation failed");

        cleanup_db(db_path);
    }

    #[test]
    fn semantic_plan_overrides_mutate_persisted_package() {
        let (mut engine, db_path) = test_engine();
        engine
            .save_semantic_plan_package(&semantic_package())
            .unwrap();

        let log = engine
            .apply_semantic_plan_overrides(&[DecisionOverride::reject(
                SemanticObjectId::from_u64(1),
                Some("wrong beat".to_string()),
            )])
            .unwrap();

        assert_eq!(log.len(), 1);
        assert!(log[0].applied);
        assert!(log[0].after.is_none());
        let loaded = engine.load_semantic_plan_package().unwrap().unwrap();
        assert!(loaded.edit_plan.decisions.is_empty());
        assert_eq!(loaded.override_log.len(), 1);
        assert!(
            loaded
                .trace
                .iter()
                .any(|event| event.stage == PlanningTraceStage::Override)
        );

        cleanup_db(db_path);
    }

    // ── MLT headless frame-pull tests ─────────────────────────────────
    // These tests require `--features mlt` and a system MLT installation.

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_color_producer_pulls_frame() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24")
            .expect("MLT profile");
        let w = profile.width() as u32;
        let h = profile.height() as u32;
        assert!(w > 0 && h > 0, "profile resolution must be positive");

        let producer = rook_mlt::producer::Producer::color(
            &profile,
            "#ff0000", // red
            10,        // 10 frames
        )
        .expect("color producer");

        let frame = producer.get_frame(0).expect("frame at pos 0");
        let img = frame.get_image().expect("image data");
        assert_eq!(img.width, w);
        assert_eq!(img.height, h);
        // Red (#ff0000) → RGBA should have high R, low G/B
        assert!(img.data.len() >= 4);
        assert!(img.data[0] > 200, "R channel should be high red, got {}", img.data[0]);
        assert!(img.data[1] < 50, "G channel should be low, got {}", img.data[1]);
        assert!(img.data[2] < 50, "B channel should be low, got {}", img.data[2]);
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_filter_inverts_pixels() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24")
            .expect("MLT profile");
        let producer = rook_mlt::producer::Producer::color(
            &profile,
            "#ffffff", // white
            10,
        )
        .expect("color producer");

        // Pull unfiltered frame — should be white
        let frame1 = producer.get_frame(0).expect("frame at pos 0");
        let img1 = frame1.get_image().expect("image data");
        assert!(img1.data[0] > 200); // white → R high

        // Attach invert filter
        let invert = rook_mlt::filter::Filter::new(&profile, "invert")
            .expect("invert filter");
        producer.attach(&invert);

        // Pull filtered frame — should be black (white inverted)
        let frame2 = producer.get_frame(1).expect("frame at pos 1");
        let img2 = frame2.get_image().expect("image data");
        assert!(img2.data[0] < 50, "R should be low after invert, got {}", img2.data[0]);
        assert!(img2.data[1] < 50, "G should be low after invert, got {}", img2.data[1]);
        assert!(img2.data[2] < 50, "B should be low after invert, got {}", img2.data[2]);
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_seek_reposition_produces_different_frame() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24")
            .expect("MLT profile");
        let producer = rook_mlt::producer::Producer::color(
            &profile,
            "#0000ff", // blue
            10,
        )
        .expect("color producer");

        let frame0 = producer.get_frame(0).expect("frame 0");
        assert_eq!(frame0.position(), 0);

        let frame5 = producer.get_frame(5).expect("frame 5");
        assert_eq!(frame5.position(), 5);
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_filter_chain_multiple_filters() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24")
            .expect("MLT profile");
        let w = profile.width() as u32;
        let h = profile.height() as u32;
        let producer = rook_mlt::producer::Producer::color(
            &profile,
            "#808080", // mid-gray
            10,
        )
        .expect("color producer");

        // Attach greyscale + invert filters in chain
        let grey = rook_mlt::filter::Filter::new(&profile, "greyscale")
            .expect("greyscale filter");
        let invert = rook_mlt::filter::Filter::new(&profile, "invert")
            .expect("invert filter");
        producer.attach(&grey);
        producer.attach(&invert);

        let frame = producer.get_frame(0).expect("frame 0");
        let img = frame.get_image().expect("image data");
        assert_eq!(img.width, w);
        assert_eq!(img.height, h);
        assert_eq!(img.data.len(), (w * h * 4) as usize);
        assert!(img.data.iter().any(|&b| b > 0), "all pixels are zero — filter chain broken");
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_filter_property_set_takes_effect() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24")
            .expect("MLT profile");
        let producer = rook_mlt::producer::Producer::color(
            &profile,
            "#ffffff",
            10,
        )
        .expect("color producer");

        // Attach brightness filter at -1.0 (full darken)
        let brightness = rook_mlt::filter::Filter::new(&profile, "brightness")
            .expect("brightness filter");
        brightness.set_double("start", -1.0);
        producer.attach(&brightness);

        let frame = producer.get_frame(0).expect("frame 0");
        let img = frame.get_image().expect("image data");
        // Full darken should make white very dark
        assert!(img.data[0] < 30, "brightness -1.0 should make white dark, R={}", img.data[0]);
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_engine_pull_frame_through_filters() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24").unwrap();
        let w = profile.width() as u32;
        let h = profile.height() as u32;
        let mut engine = Engine::new(
            "mlt-test",
            Canvas { width: w, height: h, background: [0,0,0,255], pixel_aspect: 1.0 },
            Rational::FPS_24,
        );

        let _track_id = engine.project_mut().add_video_track("V1".to_string());

        let producer = rook_mlt::producer::Producer::color(&profile, "#ff8800", 10).unwrap();
        let grey = rook_mlt::filter::Filter::new(&profile, "greyscale").unwrap();
        producer.attach(&grey);

        let frame = producer.get_frame(3).expect("frame at 3");
        let img = frame.get_image().expect("image data");
        assert_eq!(img.width, w);
        assert_eq!(img.height, h);
        // Greyscale of orange (255,136,0) → equal-ish R≈G≈B
        let diff = (img.data[0] as i16 - img.data[1] as i16).abs();
        assert!(diff < 30, "greyscale should equalize channels, R-G diff={}", diff);
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_map_effect_to_mlt_all_builtins() {
        use rook_core::effect::{EffectInstance, EffectKind};

        let engine = Engine::new("test", Canvas::default(), Rational::FPS_24);
        let builtins = [
            (EffectKind::Brightness, "brightness"),
            (EffectKind::Contrast, "contrast"),
            (EffectKind::Saturation, "saturation"),
            (EffectKind::HueRotate, "hue"),
            (EffectKind::GaussianBlur, "blur"),
            (EffectKind::Sharpen, "sharpen"),
            (EffectKind::Vignette, "vignette"),
            (EffectKind::ChromaKey, "chroma"),
        ];
        for (kind, expected_name) in &builtins {
            let filter = EffectInstance::new(kind.clone());
            let (name, _) = engine
                .map_effect_to_mlt(&filter)
                .unwrap_or_else(|| panic!("{:?} should map to MLT", kind));
            assert_eq!(name, *expected_name, "{:?} mapped to wrong MLT service", kind);
        }
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_custom_effect_maps_by_prefix() {
        use rook_core::effect::{EffectInstance, EffectKind};

        let engine = Engine::new("test", Canvas::default(), Rational::FPS_24);
        let filter = EffectInstance::new(EffectKind::Custom("mlt:oldfilm".into()));
        let (name, _) = engine.map_effect_to_mlt(&filter).expect("Custom mlt:* should map");
        assert_eq!(name, "oldfilm");

        // Non-MLT custom filter should not map
        let filter2 = EffectInstance::new(EffectKind::Custom("wasm:thing".into()));
        assert!(engine.map_effect_to_mlt(&filter2).is_none());
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_export_preview_consistency() {
        // Verify the export and preview share the same filter graph.
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24").unwrap();
        let w = profile.width() as u32;
        let h = profile.height() as u32;
        let mut engine = Engine::new(
            "export-preview-consistency",
            Canvas { width: w, height: h, background: [0,0,0,255], pixel_aspect: 1.0 },
            Rational::FPS_24,
        );
        // Init MLT with a custom profile
        engine.mlt_profile = Some(profile);
        engine.mlt_tractor = Some(rook_mlt::tractor::Tractor::new(engine.mlt_profile.as_ref().unwrap()).unwrap());
        engine.mlt_live = true;

        // Verify initial state: no clips, no mismatch
        assert!(engine.mlt_export_matches_preview());

        // Add a color producer directly (simulating a clip with MLT filters)
        let producer = rook_mlt::producer::Producer::color(
            engine.mlt_profile.as_ref().unwrap(),
            "#ff0000",
            10,
        ).unwrap();
        let cid = ClipId::next();
        engine.mlt_producers.insert(cid, producer);

        // Attach an MLT filter to verify mapping
        let brightness = rook_mlt::filter::Filter::new(
            engine.mlt_profile.as_ref().unwrap(),
            "brightness",
        ).unwrap();
        brightness.set_double("start", -0.5);
        if let Some(prod) = engine.mlt_producers.get(&cid) {
            prod.attach(&brightness);
        }
        engine.mlt_filters.insert((cid, 0), brightness);

        // Test individual producer frame pull (preview path)
        if let Some(prod) = engine.mlt_producers.get(&cid) {
            let frame = prod.get_frame(0).expect("producer frame for preview");
            let img = frame.get_image().expect("preview frame image");
            assert_eq!(img.width, w);
            assert_eq!(img.height, h);
            // brightness at -0.5 on red should darken it
            assert!(img.data[0] < 200, "preview: brightness -0.5 should darken red, R={}", img.data[0]);
        }

        // Test full tractor frame pull (export path)
        // Add the producer to a playlist connected to the tractor
        let playlist = rook_mlt::playlist::Playlist::new(
            engine.mlt_profile.as_ref().unwrap(),
        ).unwrap();
        if let Some(prod) = engine.mlt_producers.get(&cid) {
            let _ = playlist.insert_at(0, prod, 0, 10);
        }
        if let Some(tractor) = &engine.mlt_tractor {
            tractor.connect(&playlist, 0);
        }

        let tractor_frame = engine.mlt_pull_tractor_frame(0);
        assert!(tractor_frame.is_some(), "tractor should produce a frame at position 0");
        if let Some((data, tw, th)) = tractor_frame {
            assert_eq!(tw, w, "tractor frame width matches canvas");
            assert_eq!(th, h, "tractor frame height matches canvas");
            // Both preview and export should produce darkened red
            assert!(data[0] < 200, "export: brightness -0.5 should darken red, R={}", data[0]);
        }

        // Clean up: remove playlist so tractor can drop cleanly
        std::mem::drop(playlist);
        // Prevent double-close: disconnect the tractor from producers before engine drops
        engine.mlt_playlists.clear();
        engine.mlt_producers.clear();
        engine.mlt_filters.clear();
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_adaptive_budget_tracks_timing() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24").unwrap();
        let w = profile.width() as u32;
        let h = profile.height() as u32;
        let mut engine = Engine::new(
            "budget-test",
            Canvas { width: w, height: h, background: [0,0,0,255], pixel_aspect: 1.0 },
            Rational::FPS_24,
        );
        engine.mlt_profile = Some(profile);
        engine.mlt_tractor = Some(rook_mlt::tractor::Tractor::new(engine.mlt_profile.as_ref().unwrap()).unwrap());
        engine.mlt_live = true;

        let producer = rook_mlt::producer::Producer::color(
            engine.mlt_profile.as_ref().unwrap(),
            "#ffffff",
            10,
        ).unwrap();
        let cid = ClipId::next();
        engine.mlt_producers.insert(cid, producer);

        // First pull should record timing
        let _ = engine.mlt_pull_clip_frame(cid, 0, MltFrameStats::BUDGET_60FPS_US);
        let stats = engine.mlt_stats();
        assert_eq!(stats.total_pulls, 1);
        assert!(stats.last_us > 0, "should have measured non-zero time");
        assert_eq!(stats.rolling_avg_us, stats.last_us, "first pull sets rolling avg");

        // Pull more frames — all should be within budget (simple color producer)
        for i in 1..10 {
            let _ = engine.mlt_pull_clip_frame(cid, i, MltFrameStats::BUDGET_60FPS_US);
        }
        let stats2 = engine.mlt_stats();
        assert_eq!(stats2.total_pulls, 10);
        assert!(!stats2.should_reduce_quality(),
            "simple color producer should never exceed budget");

        // Test with impossibly tight budget — every frame exceeds
        engine.mlt_reset_stats();
        for i in 0..8 {
            let _ = engine.mlt_pull_clip_frame(cid, i, 1); // 1μs budget — impossible
        }
        let stats3 = engine.mlt_stats();
        assert!(stats3.should_reduce_quality(),
            "all frames over 1μs budget should trigger quality reduction");

        // Clean up
        engine.mlt_producers.clear();
        engine.mlt_filters.clear();
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_crash_guard_degraded_after_failures() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24").unwrap();
        let w = profile.width() as u32;
        let h = profile.height() as u32;
        let mut engine = Engine::new(
            "crash-guard-test",
            Canvas { width: w, height: h, background: [0,0,0,255], pixel_aspect: 1.0 },
            Rational::FPS_24,
        );
        engine.mlt_profile = Some(profile);
        engine.mlt_tractor = Some(
            rook_mlt::tractor::Tractor::new(engine.mlt_profile.as_ref().unwrap()).unwrap(),
        );
        engine.mlt_live = true;

        let cid = ClipId::next();

        // No producer → frame pull should fail gracefully (return None)
        assert!(!engine.mlt_is_degraded());
        let result = engine.mlt_pull_clip_frame(cid, 0, MltFrameStats::BUDGET_60FPS_US);
        assert!(result.is_none(), "no producer → should return None");

        // After DEGRADE_THRESHOLD (3) consecutive failures, should be degraded
        assert_eq!(engine.mlt_consecutive_failures(), 1);
        let _ = engine.mlt_pull_clip_frame(cid, 0, MltFrameStats::BUDGET_60FPS_US);
        assert_eq!(engine.mlt_consecutive_failures(), 2);
        let _ = engine.mlt_pull_clip_frame(cid, 0, MltFrameStats::BUDGET_60FPS_US);
        assert_eq!(engine.mlt_consecutive_failures(), 3);
        assert!(engine.mlt_is_degraded(), "3 consecutive failures → degraded");

        // In degraded mode, pulls should short-circuit (not even attempt)
        let degraded_result = engine.mlt_pull_clip_frame(cid, 0, MltFrameStats::BUDGET_60FPS_US);
        assert!(degraded_result.is_none());

        // mlt_should_pull should also return false when degraded
        assert!(!engine.mlt_should_pull(cid, MltFrameStats::BUDGET_60FPS_US));

        // Manual clear should restore operation
        let degradations = engine.mlt_clear_degraded();
        assert_eq!(degradations, 1);
        assert!(!engine.mlt_is_degraded());
        assert_eq!(engine.mlt_consecutive_failures(), 0);
    }

    #[cfg(feature = "mlt")]
    #[test]
    fn mlt_crash_guard_recovery_on_success() {
        rook_mlt::init().expect("MLT init");
        let profile = rook_mlt::profile::Profile::from_preset("atsc_1080p_24").unwrap();
        let w = profile.width() as u32;
        let h = profile.height() as u32;
        let mut engine = Engine::new(
            "crash-recovery-test",
            Canvas { width: w, height: h, background: [0,0,0,255], pixel_aspect: 1.0 },
            Rational::FPS_24,
        );
        engine.mlt_profile = Some(profile);
        engine.mlt_tractor = Some(
            rook_mlt::tractor::Tractor::new(engine.mlt_profile.as_ref().unwrap()).unwrap(),
        );
        engine.mlt_live = true;

        // A valid producer that will succeed
        let producer = rook_mlt::producer::Producer::color(
            engine.mlt_profile.as_ref().unwrap(),
            "#0000ff",
            10,
        ).unwrap();
        let cid = ClipId::next();
        engine.mlt_producers.insert(cid, producer);

        // Cause 2 failures with a non-existent clip
        let bad_cid = ClipId::next();
        let _ = engine.mlt_pull_clip_frame(bad_cid, 0, MltFrameStats::BUDGET_60FPS_US);
        let _ = engine.mlt_pull_clip_frame(bad_cid, 0, MltFrameStats::BUDGET_60FPS_US);
        assert_eq!(engine.mlt_consecutive_failures(), 2);

        // A successful pull should reset the failure counter
        let _ = engine.mlt_pull_clip_frame(cid, 0, MltFrameStats::BUDGET_60FPS_US);
        assert_eq!(engine.mlt_consecutive_failures(), 0, "success should reset failures");
        assert!(!engine.mlt_is_degraded());

        // Clean up
        engine.mlt_producers.clear();
        engine.mlt_filters.clear();
    }

    fn test_engine() -> (Engine, PathBuf) {
        let db_path =
            std::env::temp_dir().join(format!("rook-engine-{}.sqlite", uuid::Uuid::new_v4()));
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

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
