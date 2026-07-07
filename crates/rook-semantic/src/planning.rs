//! Candidate ranking and rough-cut edit plan generation (roadmap steps 7-8).
//!
//! This module stays on the data side of the semantic boundary: it scores
//! existing semantic objects and emits a serializable edit decision list. It
//! does not mutate the timeline or run model inference.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::graph::EventGraph;
use crate::ids::SemanticObjectId;
use crate::schema::{FrameRange, SemanticKind, SemanticObject};
use crate::sidecar::SemanticSidecar;
use rook_core::{AssetId, EditCommand, SemanticClip, TrackId};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RankingWeights {
    pub relevance: f32,
    pub quality: f32,
    pub emotion: f32,
    pub importance: f32,
    pub confidence: f32,
}

impl Default for RankingWeights {
    fn default() -> Self {
        Self {
            relevance: 0.35,
            quality: 0.20,
            emotion: 0.15,
            importance: 0.20,
            confidence: 0.10,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RankingContext {
    pub weights: RankingWeights,
    pub min_confidence: f32,
    /// Optional query/retrieval scores keyed by object id. Usually produced
    /// from `EmbeddingIndex::search`.
    pub relevance_by_object: HashMap<SemanticObjectId, f32>,
    /// Baseline relevance when there is no query hit.
    pub kind_relevance: HashMap<SemanticKind, f32>,
    /// Optional kind allow-list for a specific planning pass.
    pub include_kinds: Option<HashSet<SemanticKind>>,
}

impl Default for RankingContext {
    fn default() -> Self {
        let mut kind_relevance = HashMap::new();
        kind_relevance.insert(SemanticKind::Shot, 0.85);
        kind_relevance.insert(SemanticKind::Action, 0.75);
        kind_relevance.insert(SemanticKind::Dialogue, 0.70);
        kind_relevance.insert(SemanticKind::AudioEvent, 0.55);
        kind_relevance.insert(SemanticKind::Emotion, 0.55);
        kind_relevance.insert(SemanticKind::Person, 0.50);
        kind_relevance.insert(SemanticKind::Location, 0.45);
        kind_relevance.insert(SemanticKind::Generated, 0.40);

        Self {
            weights: RankingWeights::default(),
            min_confidence: 0.0,
            relevance_by_object: HashMap::new(),
            kind_relevance,
            include_kinds: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CandidateScore {
    pub total: f32,
    pub relevance: f32,
    pub quality: f32,
    pub emotion: f32,
    pub importance: f32,
    pub confidence: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateMoment {
    pub object_id: SemanticObjectId,
    pub asset_id: AssetId,
    pub kind: SemanticKind,
    pub range: FrameRange,
    pub label: String,
    pub score: CandidateScore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionSuggestion {
    Cut,
    CrossDissolve { duration_frames: i64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditDecision {
    pub object_id: SemanticObjectId,
    pub source_asset_id: AssetId,
    pub source_kind: SemanticKind,
    pub source_range: FrameRange,
    pub timeline_range: FrameRange,
    pub label: String,
    pub score: f32,
    pub transition: TransitionSuggestion,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditPlan {
    pub decisions: Vec<EditDecision>,
    pub duration_frames: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditPlanConfig {
    pub max_events: usize,
    pub min_duration_frames: i64,
    pub max_duration_frames: i64,
    pub transition_frames: i64,
    pub avoid_source_overlaps: bool,
}

impl Default for EditPlanConfig {
    fn default() -> Self {
        Self {
            max_events: 24,
            min_duration_frames: 12,
            max_duration_frames: 240,
            transition_frames: 12,
            avoid_source_overlaps: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanIssueKind {
    TimelineGap,
    TimelineOverlap,
    LowQualitySegment,
    MissingBroll,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanIssue {
    pub kind: PlanIssueKind,
    pub timeline_range: FrameRange,
    pub related_objects: Vec<SemanticObjectId>,
    /// 0.0-1.0, used to prioritize downstream repair work.
    pub severity: f32,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlanDiagnosticsConfig {
    pub min_gap_frames: i64,
    pub low_score_threshold: f32,
    /// Dialogue longer than this without nearby non-dialogue material asks
    /// for generated or retrieved B-roll.
    pub dialogue_needs_broll_frames: i64,
}

impl Default for PlanDiagnosticsConfig {
    fn default() -> Self {
        Self {
            min_gap_frames: 12,
            low_score_threshold: 0.45,
            dialogue_needs_broll_frames: 180,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrerenderJobKind {
    GenerateBroll,
    InpaintGap,
    AudioExtension,
    Stabilize,
    ColorCorrect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrerenderRequest {
    pub kind: PrerenderJobKind,
    pub timeline_range: FrameRange,
    pub source_asset_id: Option<AssetId>,
    pub related_objects: Vec<SemanticObjectId>,
    /// Larger values run earlier.
    pub priority: f32,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineInjectionConfig {
    pub track_id: TrackId,
    pub include_media_clips: bool,
    pub include_semantic_clips: bool,
    pub batch_label: String,
}

impl TimelineInjectionConfig {
    pub fn new(track_id: TrackId) -> Self {
        Self {
            track_id,
            include_media_clips: true,
            include_semantic_clips: true,
            batch_label: "AI rough cut".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionOverrideAction {
    Approve,
    Reject,
    RequestChange,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionOverride {
    pub object_id: SemanticObjectId,
    pub action: DecisionOverrideAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_source_range: Option<FrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_timeline_range: Option<FrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_transition: Option<TransitionSuggestion>,
}

impl DecisionOverride {
    pub fn approve(object_id: SemanticObjectId, reason: impl Into<Option<String>>) -> Self {
        Self {
            object_id,
            action: DecisionOverrideAction::Approve,
            reason: reason.into(),
            new_source_range: None,
            new_timeline_range: None,
            new_label: None,
            new_score: None,
            new_transition: None,
        }
    }

    pub fn reject(object_id: SemanticObjectId, reason: impl Into<Option<String>>) -> Self {
        Self {
            object_id,
            action: DecisionOverrideAction::Reject,
            reason: reason.into(),
            new_source_range: None,
            new_timeline_range: None,
            new_label: None,
            new_score: None,
            new_transition: None,
        }
    }

    pub fn request_change(object_id: SemanticObjectId) -> Self {
        Self {
            object_id,
            action: DecisionOverrideAction::RequestChange,
            reason: None,
            new_source_range: None,
            new_timeline_range: None,
            new_label: None,
            new_score: None,
            new_transition: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverrideLogEntry {
    pub object_id: SemanticObjectId,
    pub action: DecisionOverrideAction,
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<EditDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<EditDecision>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverrideApplyResult {
    pub plan: EditPlan,
    pub log: Vec<OverrideLogEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanningTraceStage {
    Ranking,
    EditPlan,
    Diagnostics,
    Prerender,
    Override,
    Persistence,
    IpcApply,
    JobFeedback,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanningTraceEvent {
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub stage: PlanningTraceStage,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_objects: Vec<SemanticObjectId>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub metadata: serde_json::Value,
}

impl PlanningTraceEvent {
    pub fn new(stage: PlanningTraceStage, message: impl Into<String>) -> Self {
        Self {
            timestamp: chrono::Utc::now(),
            stage,
            message: message.into(),
            related_objects: Vec::new(),
            metadata: serde_json::Value::Null,
        }
    }

    pub fn with_related_objects(mut self, object_ids: Vec<SemanticObjectId>) -> Self {
        self.related_objects = object_ids;
        self
    }

    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = metadata;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanAgentContribution {
    pub agent_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_hash: Option<String>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_objects: Vec<SemanticObjectId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_objects: Vec<SemanticObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl PlanAgentContribution {
    pub fn new(agent_id: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            role: role.into(),
            model: None,
            prompt_hash: None,
            started_at: chrono::Utc::now(),
            completed_at: None,
            input_objects: Vec::new(),
            output_objects: Vec::new(),
            notes: None,
        }
    }

    pub fn complete(mut self) -> Self {
        self.completed_at = Some(chrono::Utc::now());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticPlanPackage {
    pub schema_version: u32,
    pub generated_at: chrono::DateTime<chrono::Utc>,
    pub ranked_candidates: Vec<CandidateMoment>,
    pub edit_plan: EditPlan,
    pub issues: Vec<PlanIssue>,
    pub prerender_requests: Vec<PrerenderRequest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub override_log: Vec<OverrideLogEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_contributions: Vec<PlanAgentContribution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace: Vec<PlanningTraceEvent>,
}

impl SemanticPlanPackage {
    pub fn new(
        ranked_candidates: Vec<CandidateMoment>,
        edit_plan: EditPlan,
        issues: Vec<PlanIssue>,
        prerender_requests: Vec<PrerenderRequest>,
    ) -> Self {
        Self {
            schema_version: 1,
            generated_at: chrono::Utc::now(),
            ranked_candidates,
            edit_plan,
            issues,
            prerender_requests,
            override_log: Vec::new(),
            agent_contributions: Vec::new(),
            trace: Vec::new(),
        }
    }

    pub fn with_override_log(mut self, log: Vec<OverrideLogEntry>) -> Self {
        self.override_log = log;
        self
    }

    pub fn with_agent_contribution(mut self, contribution: PlanAgentContribution) -> Self {
        self.agent_contributions.push(contribution);
        self
    }

    pub fn with_trace_event(mut self, event: PlanningTraceEvent) -> Self {
        self.trace.push(event);
        self
    }
}

#[derive(Debug, Clone)]
pub struct SemanticPlanBuildConfig {
    pub ranking: RankingContext,
    pub edit_plan: EditPlanConfig,
    pub diagnostics: PlanDiagnosticsConfig,
    pub agent_contribution: Option<PlanAgentContribution>,
}

impl Default for SemanticPlanBuildConfig {
    fn default() -> Self {
        Self {
            ranking: RankingContext::default(),
            edit_plan: EditPlanConfig::default(),
            diagnostics: PlanDiagnosticsConfig::default(),
            agent_contribution: None,
        }
    }
}

pub fn build_semantic_plan_package(
    sidecars: &[&SemanticSidecar],
    graph: &EventGraph,
    config: SemanticPlanBuildConfig,
) -> SemanticPlanPackage {
    let ranked_candidates = rank_candidates(sidecars, graph, &config.ranking);
    let ranked_count = ranked_candidates.len();

    let edit_plan = generate_initial_edit_plan(&ranked_candidates, config.edit_plan);
    let decision_count = edit_plan.decisions.len();
    let duration_frames = edit_plan.duration_frames;

    let issues = diagnose_edit_plan(&edit_plan, config.diagnostics);
    let issue_count = issues.len();

    let prerender_requests = prerender_requests_for_issues(&issues, &edit_plan);
    let prerender_count = prerender_requests.len();

    let mut package =
        SemanticPlanPackage::new(ranked_candidates, edit_plan, issues, prerender_requests);
    if let Some(contribution) = config.agent_contribution {
        package.agent_contributions.push(contribution);
    }
    package.trace.push(
        PlanningTraceEvent::new(PlanningTraceStage::Ranking, "ranked semantic candidates")
            .with_metadata(serde_json::json!({ "candidate_count": ranked_count })),
    );
    package.trace.push(
        PlanningTraceEvent::new(PlanningTraceStage::EditPlan, "generated initial edit plan")
            .with_metadata(serde_json::json!({
                "decision_count": decision_count,
                "duration_frames": duration_frames,
            })),
    );
    package.trace.push(
        PlanningTraceEvent::new(PlanningTraceStage::Diagnostics, "diagnosed edit plan")
            .with_metadata(serde_json::json!({ "issue_count": issue_count })),
    );
    package.trace.push(
        PlanningTraceEvent::new(PlanningTraceStage::Prerender, "scheduled prerender requests")
            .with_metadata(serde_json::json!({ "request_count": prerender_count })),
    );
    package
}

pub fn rank_candidates(
    sidecars: &[&SemanticSidecar],
    graph: &EventGraph,
    context: &RankingContext,
) -> Vec<CandidateMoment> {
    let weights = normalized_weights(context.weights);
    let mut ranked = Vec::new();

    for sidecar in sidecars {
        for object in &sidecar.objects {
            if object.confidence < context.min_confidence {
                continue;
            }
            if let Some(include) = &context.include_kinds {
                if !include.contains(&object.kind) {
                    continue;
                }
            }
            ranked.push(score_object(object, graph, context, weights));
        }
    }

    ranked.sort_by(|a, b| {
        b.score
            .total
            .total_cmp(&a.score.total)
            .then_with(|| a.asset_id.0.cmp(&b.asset_id.0))
            .then_with(|| a.range.start_frame.cmp(&b.range.start_frame))
    });
    ranked
}

pub fn generate_initial_edit_plan(ranked: &[CandidateMoment], config: EditPlanConfig) -> EditPlan {
    let mut selected: Vec<CandidateMoment> = Vec::new();

    for candidate in ranked {
        if selected.len() >= config.max_events {
            break;
        }
        let duration = candidate.range.duration();
        if duration < config.min_duration_frames {
            continue;
        }
        if config.avoid_source_overlaps
            && selected.iter().any(|prev| {
                prev.asset_id == candidate.asset_id && prev.range.overlaps(&candidate.range)
            })
        {
            continue;
        }
        selected.push(candidate.clone());
    }

    let mut timeline_cursor = 0;
    let mut decisions = Vec::with_capacity(selected.len());
    for (idx, candidate) in selected.iter().enumerate() {
        let source_duration = candidate
            .range
            .duration()
            .min(config.max_duration_frames)
            .max(0);
        if source_duration == 0 {
            continue;
        }
        let source_range = FrameRange::new(
            candidate.range.start_frame,
            candidate.range.start_frame + source_duration,
        );
        let timeline_range = FrameRange::new(timeline_cursor, timeline_cursor + source_duration);
        let transition = if idx == 0 || config.transition_frames <= 0 {
            TransitionSuggestion::Cut
        } else {
            TransitionSuggestion::CrossDissolve {
                duration_frames: config.transition_frames.min(source_duration / 2),
            }
        };

        decisions.push(EditDecision {
            object_id: candidate.object_id,
            source_asset_id: candidate.asset_id,
            source_kind: candidate.kind,
            source_range,
            timeline_range,
            label: candidate.label.clone(),
            score: candidate.score.total,
            transition,
        });
        timeline_cursor += source_duration;
    }

    EditPlan {
        decisions,
        duration_frames: timeline_cursor,
    }
}

pub fn diagnose_edit_plan(plan: &EditPlan, config: PlanDiagnosticsConfig) -> Vec<PlanIssue> {
    let mut issues = Vec::new();
    let mut sorted = plan.decisions.clone();
    sorted.sort_by_key(|d| (d.timeline_range.start_frame, d.timeline_range.end_frame));

    let mut cursor = 0;
    for decision in &sorted {
        if decision.timeline_range.start_frame > cursor {
            let gap = FrameRange::new(cursor, decision.timeline_range.start_frame);
            if gap.duration() >= config.min_gap_frames {
                issues.push(PlanIssue {
                    kind: PlanIssueKind::TimelineGap,
                    timeline_range: gap,
                    related_objects: vec![decision.object_id],
                    severity: severity_from_duration(gap.duration(), config.min_gap_frames * 8),
                    reason: "empty timeline range before selected material".to_string(),
                });
            }
        } else if decision.timeline_range.start_frame < cursor {
            let overlap = FrameRange::new(decision.timeline_range.start_frame, cursor);
            issues.push(PlanIssue {
                kind: PlanIssueKind::TimelineOverlap,
                timeline_range: overlap,
                related_objects: vec![decision.object_id],
                severity: severity_from_duration(overlap.duration(), config.min_gap_frames * 4),
                reason: "selected material overlaps prior decision".to_string(),
            });
        }

        if decision.score < config.low_score_threshold {
            issues.push(PlanIssue {
                kind: PlanIssueKind::LowQualitySegment,
                timeline_range: decision.timeline_range,
                related_objects: vec![decision.object_id],
                severity: clamp01(config.low_score_threshold - decision.score),
                reason: "candidate score below quality threshold".to_string(),
            });
        }

        cursor = cursor.max(decision.timeline_range.end_frame);
    }

    for decision in &sorted {
        if looks_like_dialogue(decision)
            && decision.timeline_range.duration() >= config.dialogue_needs_broll_frames
            && !has_nearby_visual_cover(&sorted, decision)
        {
            issues.push(PlanIssue {
                kind: PlanIssueKind::MissingBroll,
                timeline_range: decision.timeline_range,
                related_objects: vec![decision.object_id],
                severity: severity_from_duration(
                    decision.timeline_range.duration(),
                    config.dialogue_needs_broll_frames * 2,
                ),
                reason: "long dialogue span has no nearby visual cover".to_string(),
            });
        }
    }

    issues.sort_by(|a, b| {
        b.severity.total_cmp(&a.severity).then_with(|| {
            a.timeline_range
                .start_frame
                .cmp(&b.timeline_range.start_frame)
        })
    });
    issues
}

pub fn prerender_requests_for_issues(
    issues: &[PlanIssue],
    plan: &EditPlan,
) -> Vec<PrerenderRequest> {
    let mut requests = Vec::new();
    for issue in issues {
        let source_asset_id = issue
            .related_objects
            .first()
            .and_then(|id| decision_for_object(plan, *id))
            .map(|d| d.source_asset_id);
        let kind = match issue.kind {
            PlanIssueKind::TimelineGap => PrerenderJobKind::InpaintGap,
            PlanIssueKind::TimelineOverlap => continue,
            PlanIssueKind::LowQualitySegment => PrerenderJobKind::ColorCorrect,
            PlanIssueKind::MissingBroll => PrerenderJobKind::GenerateBroll,
        };

        requests.push(PrerenderRequest {
            kind,
            timeline_range: issue.timeline_range,
            source_asset_id,
            related_objects: issue.related_objects.clone(),
            priority: prerender_priority(issue),
            reason: issue.reason.clone(),
        });
    }
    prioritize_prerender_requests(&mut requests);
    requests
}

pub fn prioritize_prerender_requests(requests: &mut [PrerenderRequest]) {
    requests.sort_by(|a, b| {
        b.priority
            .total_cmp(&a.priority)
            .then_with(|| {
                a.timeline_range
                    .start_frame
                    .cmp(&b.timeline_range.start_frame)
            })
            .then_with(|| request_kind_rank(a.kind).cmp(&request_kind_rank(b.kind)))
    });
}

pub fn edit_plan_to_timeline_commands(
    plan: &EditPlan,
    config: &TimelineInjectionConfig,
) -> EditCommand {
    EditCommand::Batch {
        label: config.batch_label.clone(),
        commands: edit_plan_command_list(plan, config),
    }
}

pub fn edit_plan_command_list(
    plan: &EditPlan,
    config: &TimelineInjectionConfig,
) -> Vec<EditCommand> {
    let mut commands = Vec::new();
    let mut decisions = plan.decisions.clone();
    decisions.sort_by_key(|d| (d.timeline_range.start_frame, d.timeline_range.end_frame));

    for decision in &decisions {
        if config.include_media_clips {
            commands.push(EditCommand::InsertClip {
                asset_id: decision.source_asset_id,
                track_id: config.track_id,
                position: decision.timeline_range.start_frame,
                source_in: decision.source_range.start_frame,
                source_out: decision.source_range.end_frame,
                link_group_id: None,
            });
        }
        if config.include_semantic_clips {
            commands.push(EditCommand::AddSemanticClip {
                semantic_clip: semantic_clip_for_decision(decision),
            });
        }
    }

    commands
}

pub fn apply_decision_overrides(
    plan: &EditPlan,
    overrides: &[DecisionOverride],
) -> OverrideApplyResult {
    let mut plan = plan.clone();
    let mut log = Vec::new();

    for override_request in overrides {
        let Some(idx) = plan
            .decisions
            .iter()
            .position(|d| d.object_id == override_request.object_id)
        else {
            log.push(OverrideLogEntry {
                object_id: override_request.object_id,
                action: override_request.action,
                applied: false,
                reason: override_request.reason.clone(),
                before: None,
                after: None,
            });
            continue;
        };

        let before = plan.decisions[idx].clone();
        match override_request.action {
            DecisionOverrideAction::Approve => {
                log.push(OverrideLogEntry {
                    object_id: override_request.object_id,
                    action: override_request.action,
                    applied: true,
                    reason: override_request.reason.clone(),
                    before: Some(before.clone()),
                    after: Some(before),
                });
            }
            DecisionOverrideAction::Reject => {
                plan.decisions.remove(idx);
                log.push(OverrideLogEntry {
                    object_id: override_request.object_id,
                    action: override_request.action,
                    applied: true,
                    reason: override_request.reason.clone(),
                    before: Some(before),
                    after: None,
                });
            }
            DecisionOverrideAction::RequestChange => {
                let mut after = before.clone();
                if let Some(range) = override_request.new_source_range {
                    after.source_range = range;
                }
                if let Some(range) = override_request.new_timeline_range {
                    after.timeline_range = range;
                }
                if let Some(label) = &override_request.new_label {
                    after.label = label.clone();
                }
                if let Some(score) = override_request.new_score {
                    after.score = clamp01(score);
                }
                if let Some(transition) = override_request.new_transition {
                    after.transition = transition;
                }
                plan.decisions[idx] = after.clone();
                log.push(OverrideLogEntry {
                    object_id: override_request.object_id,
                    action: override_request.action,
                    applied: true,
                    reason: override_request.reason.clone(),
                    before: Some(before),
                    after: Some(after),
                });
            }
        }
    }

    plan.decisions
        .sort_by_key(|d| (d.timeline_range.start_frame, d.timeline_range.end_frame));
    plan.duration_frames = plan
        .decisions
        .iter()
        .map(|d| d.timeline_range.end_frame)
        .max()
        .unwrap_or(0);

    OverrideApplyResult { plan, log }
}

fn score_object(
    object: &SemanticObject,
    graph: &EventGraph,
    context: &RankingContext,
    weights: RankingWeights,
) -> CandidateMoment {
    let relevance = context
        .relevance_by_object
        .get(&object.id)
        .copied()
        .or_else(|| context.kind_relevance.get(&object.kind).copied())
        .unwrap_or(0.5);
    let quality = number_attr(
        &object.attributes,
        &["quality", "quality_score", "aesthetic_score"],
    )
    .unwrap_or(object.confidence);
    let emotion = number_attr(
        &object.attributes,
        &["emotion_score", "emotional_intensity", "intensity"],
    )
    .unwrap_or(if object.kind == SemanticKind::Emotion {
        object.confidence
    } else {
        0.0
    });
    let importance = number_attr(
        &object.attributes,
        &[
            "importance",
            "importance_score",
            "salience",
            "salience_score",
        ],
    )
    .unwrap_or_else(|| graph_importance(object.id, graph));
    let confidence = object.confidence;

    let score = CandidateScore {
        relevance: clamp01(relevance),
        quality: clamp01(quality),
        emotion: clamp01(emotion),
        importance: clamp01(importance),
        confidence: clamp01(confidence),
        total: 0.0,
    };
    let total = clamp01(
        score.relevance * weights.relevance
            + score.quality * weights.quality
            + score.emotion * weights.emotion
            + score.importance * weights.importance
            + score.confidence * weights.confidence,
    );

    CandidateMoment {
        object_id: object.id,
        asset_id: object.source_asset_id,
        kind: object.kind,
        range: object.range,
        label: object.label.clone(),
        score: CandidateScore { total, ..score },
    }
}

fn normalized_weights(mut weights: RankingWeights) -> RankingWeights {
    weights.relevance = weights.relevance.max(0.0);
    weights.quality = weights.quality.max(0.0);
    weights.emotion = weights.emotion.max(0.0);
    weights.importance = weights.importance.max(0.0);
    weights.confidence = weights.confidence.max(0.0);

    let sum = weights.relevance
        + weights.quality
        + weights.emotion
        + weights.importance
        + weights.confidence;
    if sum <= f32::EPSILON || !sum.is_finite() {
        return RankingWeights::default();
    }

    weights.relevance /= sum;
    weights.quality /= sum;
    weights.emotion /= sum;
    weights.importance /= sum;
    weights.confidence /= sum;
    weights
}

fn graph_importance(object_id: SemanticObjectId, graph: &EventGraph) -> f32 {
    let degree = graph
        .edges()
        .iter()
        .filter(|edge| edge.from == object_id || edge.to == object_id)
        .count();
    (degree as f32 / 4.0).min(1.0)
}

fn number_attr(attrs: &serde_json::Value, keys: &[&str]) -> Option<f32> {
    let object = attrs.as_object()?;
    for key in keys {
        let Some(value) = object.get(*key) else {
            continue;
        };
        if let Some(n) = value.as_f64() {
            if n.is_finite() {
                return Some(n as f32);
            }
        }
    }
    None
}

fn clamp01(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn severity_from_duration(duration: i64, full_scale: i64) -> f32 {
    if full_scale <= 0 {
        return 1.0;
    }
    clamp01(duration.max(0) as f32 / full_scale as f32)
}

fn looks_like_dialogue(decision: &EditDecision) -> bool {
    decision.source_kind == SemanticKind::Dialogue
}

fn has_nearby_visual_cover(decisions: &[EditDecision], dialogue: &EditDecision) -> bool {
    decisions.iter().any(|candidate| {
        candidate.object_id != dialogue.object_id
            && !looks_like_dialogue(candidate)
            && candidate.timeline_range.overlaps(&dialogue.timeline_range)
    })
}

fn decision_for_object(plan: &EditPlan, id: SemanticObjectId) -> Option<&EditDecision> {
    plan.decisions.iter().find(|d| d.object_id == id)
}

fn prerender_priority(issue: &PlanIssue) -> f32 {
    let kind_weight = match issue.kind {
        PlanIssueKind::TimelineGap => 0.90,
        PlanIssueKind::MissingBroll => 0.75,
        PlanIssueKind::LowQualitySegment => 0.55,
        PlanIssueKind::TimelineOverlap => 0.0,
    };
    clamp01(issue.severity * 0.7 + kind_weight * 0.3)
}

fn request_kind_rank(kind: PrerenderJobKind) -> u8 {
    match kind {
        PrerenderJobKind::InpaintGap => 0,
        PrerenderJobKind::GenerateBroll => 1,
        PrerenderJobKind::AudioExtension => 2,
        PrerenderJobKind::Stabilize => 3,
        PrerenderJobKind::ColorCorrect => 4,
    }
}

fn semantic_clip_for_decision(decision: &EditDecision) -> SemanticClip {
    SemanticClip {
        id: decision.object_id.0,
        label: decision.label.clone(),
        semantic_type: semantic_kind_name(decision.source_kind).to_string(),
        start_frame: decision.timeline_range.start_frame,
        duration_frames: decision.timeline_range.duration(),
        prompt_schema: Some(serde_json::json!({
            "semantic_object_id": decision.object_id,
            "source_asset_id": decision.source_asset_id,
            "source_kind": decision.source_kind,
            "source_range": decision.source_range,
            "timeline_range": decision.timeline_range,
            "score": decision.score,
            "transition": decision.transition,
        })),
    }
}

fn semantic_kind_name(kind: SemanticKind) -> &'static str {
    match kind {
        SemanticKind::Shot => "shot",
        SemanticKind::Person => "person",
        SemanticKind::Object => "object",
        SemanticKind::Action => "action",
        SemanticKind::Dialogue => "dialogue",
        SemanticKind::AudioEvent => "audio_event",
        SemanticKind::Emotion => "emotion",
        SemanticKind::Location => "location",
        SemanticKind::Generated => "generated",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::AnalysisPassId;
    use crate::schema::FrameRange;
    use crate::sidecar::{AnalysisKind, AnalysisPass};
    use serde_json::json;

    fn sidecar_with(objects: Vec<SemanticObject>) -> SemanticSidecar {
        let mut sc = SemanticSidecar::new(AssetId::from_u64(1), "/a.mp4");
        let pass = AnalysisPass {
            id: AnalysisPassId::next(),
            kind: AnalysisKind::SceneDetection,
            model: "test".into(),
            model_version: "1".into(),
            completed_at: chrono::Utc::now(),
        };
        sc.merge_pass(pass, objects);
        sc
    }

    fn obj(kind: SemanticKind, start: i64, end: i64, label: &str) -> SemanticObject {
        SemanticObject::new(
            kind,
            AssetId::from_u64(1),
            FrameRange::new(start, end),
            label,
            0.8,
            AnalysisPassId::nil(),
        )
    }

    #[test]
    fn ranks_by_weighted_candidate_scores() {
        let mut best = obj(SemanticKind::Action, 0, 100, "best");
        best.attributes = json!({
            "quality_score": 0.95,
            "emotion_score": 0.90,
            "importance_score": 0.90
        });
        let mut weak = obj(SemanticKind::Shot, 100, 200, "weak");
        weak.attributes = json!({
            "quality_score": 0.20,
            "importance_score": 0.10
        });
        let best_id = best.id;
        let sc = sidecar_with(vec![weak, best]);
        let graph = EventGraph::build(&[&sc]);

        let ranked = rank_candidates(&[&sc], &graph, &RankingContext::default());
        assert_eq!(ranked[0].object_id, best_id);
        assert!(ranked[0].score.total > ranked[1].score.total);
    }

    #[test]
    fn relevance_hits_can_override_kind_defaults() {
        let shot = obj(SemanticKind::Shot, 0, 100, "shot");
        let dialogue = obj(SemanticKind::Dialogue, 100, 200, "line");
        let dialogue_id = dialogue.id;
        let sc = sidecar_with(vec![shot, dialogue]);
        let graph = EventGraph::build(&[&sc]);
        let mut ctx = RankingContext::default();
        ctx.relevance_by_object.insert(dialogue_id, 1.0);

        let ranked = rank_candidates(&[&sc], &graph, &ctx);
        assert_eq!(ranked[0].object_id, dialogue_id);
    }

    #[test]
    fn edit_plan_is_sequential_and_skips_source_overlaps() {
        let mut a = obj(SemanticKind::Shot, 0, 100, "a");
        let mut b = obj(SemanticKind::Shot, 50, 140, "b");
        let mut c = obj(SemanticKind::Shot, 200, 500, "c");
        a.attributes = json!({ "importance_score": 1.0 });
        b.attributes = json!({ "importance_score": 0.9 });
        c.attributes = json!({ "importance_score": 0.8 });
        let sc = sidecar_with(vec![a, b, c]);
        let graph = EventGraph::build(&[&sc]);
        let ranked = rank_candidates(&[&sc], &graph, &RankingContext::default());

        let plan = generate_initial_edit_plan(
            &ranked,
            EditPlanConfig {
                max_events: 3,
                max_duration_frames: 120,
                ..EditPlanConfig::default()
            },
        );

        assert_eq!(plan.decisions.len(), 2);
        assert_eq!(plan.decisions[0].timeline_range, FrameRange::new(0, 100));
        assert_eq!(plan.decisions[1].timeline_range, FrameRange::new(100, 220));
        assert_eq!(
            plan.decisions[1].transition,
            TransitionSuggestion::CrossDissolve {
                duration_frames: 12
            }
        );
        assert_eq!(plan.duration_frames, 220);
    }

    #[test]
    fn diagnostics_find_gaps_overlaps_and_low_scores() {
        let plan = EditPlan {
            decisions: vec![
                decision(1, SemanticKind::Shot, 0, 100, 0, 100, 0.9, "a"),
                decision(2, SemanticKind::Shot, 200, 300, 140, 240, 0.4, "b"),
                decision(3, SemanticKind::Action, 300, 380, 220, 300, 0.8, "c"),
            ],
            duration_frames: 300,
        };

        let issues = diagnose_edit_plan(&plan, PlanDiagnosticsConfig::default());
        assert!(issues.iter().any(|i| i.kind == PlanIssueKind::TimelineGap
            && i.timeline_range == FrameRange::new(100, 140)));
        assert!(
            issues
                .iter()
                .any(|i| i.kind == PlanIssueKind::TimelineOverlap
                    && i.timeline_range == FrameRange::new(220, 240))
        );
        assert!(
            issues
                .iter()
                .any(|i| i.kind == PlanIssueKind::LowQualitySegment
                    && i.related_objects == vec![SemanticObjectId::from_u64(2)])
        );
    }

    #[test]
    fn diagnostics_flag_long_dialogue_without_visual_cover() {
        let plan = EditPlan {
            decisions: vec![decision(
                1,
                SemanticKind::Dialogue,
                0,
                300,
                0,
                300,
                0.9,
                "interview answer",
            )],
            duration_frames: 300,
        };

        let issues = diagnose_edit_plan(&plan, PlanDiagnosticsConfig::default());
        assert_eq!(issues[0].kind, PlanIssueKind::MissingBroll);
        assert_eq!(issues[0].timeline_range, FrameRange::new(0, 300));
    }

    #[test]
    fn diagnostics_do_not_flag_dialogue_with_visual_cover() {
        let plan = EditPlan {
            decisions: vec![
                decision(
                    1,
                    SemanticKind::Dialogue,
                    0,
                    300,
                    0,
                    300,
                    0.9,
                    "interview answer",
                ),
                decision(2, SemanticKind::Shot, 500, 680, 60, 240, 0.8, "cutaway"),
            ],
            duration_frames: 300,
        };

        let issues = diagnose_edit_plan(&plan, PlanDiagnosticsConfig::default());
        assert!(!issues.iter().any(|i| i.kind == PlanIssueKind::MissingBroll));
    }

    #[test]
    fn prerender_requests_are_typed_and_prioritized() {
        let plan = EditPlan {
            decisions: vec![
                decision(1, SemanticKind::Shot, 0, 100, 0, 100, 0.9, "a"),
                decision(2, SemanticKind::Shot, 200, 300, 180, 280, 0.2, "weak"),
            ],
            duration_frames: 280,
        };
        let issues = diagnose_edit_plan(&plan, PlanDiagnosticsConfig::default());
        let requests = prerender_requests_for_issues(&issues, &plan);

        assert_eq!(requests[0].kind, PrerenderJobKind::InpaintGap);
        assert!(
            requests
                .iter()
                .any(|r| r.kind == PrerenderJobKind::ColorCorrect
                    && r.related_objects == vec![SemanticObjectId::from_u64(2)])
        );
        assert!(
            requests
                .windows(2)
                .all(|pair| pair[0].priority >= pair[1].priority)
        );
    }

    #[test]
    fn build_semantic_plan_package_runs_full_pipeline_with_trace() {
        let mut shot = obj(SemanticKind::Shot, 0, 100, "opening");
        shot.attributes = json!({ "importance_score": 1.0, "quality_score": 0.9 });
        let dialogue = obj(SemanticKind::Dialogue, 120, 420, "interview");
        let sc = sidecar_with(vec![dialogue, shot]);
        let graph = EventGraph::build(&[&sc]);
        let mut contribution = PlanAgentContribution::new("agent-1", "package_builder").complete();
        contribution.model = Some("planner-test".to_string());

        let package = build_semantic_plan_package(
            &[&sc],
            &graph,
            SemanticPlanBuildConfig {
                edit_plan: EditPlanConfig {
                    max_events: 2,
                    max_duration_frames: 360,
                    ..EditPlanConfig::default()
                },
                agent_contribution: Some(contribution),
                ..SemanticPlanBuildConfig::default()
            },
        );

        assert_eq!(package.ranked_candidates.len(), 2);
        assert_eq!(package.edit_plan.decisions.len(), 2);
        assert_eq!(package.agent_contributions.len(), 1);
        assert_eq!(package.agent_contributions[0].agent_id, "agent-1");
        assert!(
            package
                .issues
                .iter()
                .any(|issue| issue.kind == PlanIssueKind::MissingBroll)
        );
        assert!(
            package
                .prerender_requests
                .iter()
                .any(|request| request.kind == PrerenderJobKind::GenerateBroll)
        );

        let stages: Vec<_> = package.trace.iter().map(|event| event.stage).collect();
        assert_eq!(
            stages,
            vec![
                PlanningTraceStage::Ranking,
                PlanningTraceStage::EditPlan,
                PlanningTraceStage::Diagnostics,
                PlanningTraceStage::Prerender,
            ]
        );
        assert_eq!(package.trace[0].metadata["candidate_count"], 2);
        assert_eq!(package.trace[1].metadata["decision_count"], 2);
        assert_eq!(
            package.trace[2].metadata["issue_count"],
            package.issues.len()
        );
        assert_eq!(
            package.trace[3].metadata["request_count"],
            package.prerender_requests.len()
        );
    }

    #[test]
    fn edit_plan_converts_to_timeline_insert_and_semantic_commands() {
        let track_id = TrackId::from_u64(9);
        let plan = EditPlan {
            decisions: vec![
                decision(2, SemanticKind::Dialogue, 200, 300, 100, 200, 0.8, "line"),
                decision(1, SemanticKind::Shot, 0, 100, 0, 100, 0.9, "shot"),
            ],
            duration_frames: 200,
        };

        let commands = edit_plan_command_list(&plan, &TimelineInjectionConfig::new(track_id));
        assert_eq!(commands.len(), 4);
        match &commands[0] {
            EditCommand::InsertClip {
                asset_id,
                track_id: got_track_id,
                position,
                source_in,
                source_out,
                ..
            } => {
                assert_eq!(*asset_id, AssetId::from_u64(1));
                assert_eq!(*got_track_id, track_id);
                assert_eq!(*position, 0);
                assert_eq!(*source_in, 0);
                assert_eq!(*source_out, 100);
            }
            other => panic!("expected insert command, got {other:?}"),
        }
        match &commands[1] {
            EditCommand::AddSemanticClip { semantic_clip } => {
                assert_eq!(semantic_clip.id, 1);
                assert_eq!(semantic_clip.semantic_type, "shot");
                assert_eq!(semantic_clip.start_frame, 0);
                assert_eq!(semantic_clip.duration_frames, 100);
                assert!(semantic_clip.prompt_schema.is_some());
            }
            other => panic!("expected semantic command, got {other:?}"),
        }
    }

    #[test]
    fn edit_plan_converts_to_batch_and_can_emit_semantic_only() {
        let track_id = TrackId::from_u64(9);
        let plan = EditPlan {
            decisions: vec![decision(1, SemanticKind::Shot, 0, 100, 0, 100, 0.9, "shot")],
            duration_frames: 100,
        };
        let mut config = TimelineInjectionConfig::new(track_id);
        config.include_media_clips = false;
        config.batch_label = "semantic overlays".to_string();

        let batch = edit_plan_to_timeline_commands(&plan, &config);
        match batch {
            EditCommand::Batch { label, commands } => {
                assert_eq!(label, "semantic overlays");
                assert_eq!(commands.len(), 1);
                assert!(matches!(commands[0], EditCommand::AddSemanticClip { .. }));
            }
            other => panic!("expected batch command, got {other:?}"),
        }
    }

    #[test]
    fn decision_overrides_reject_and_recompute_duration() {
        let plan = EditPlan {
            decisions: vec![
                decision(1, SemanticKind::Shot, 0, 100, 0, 100, 0.9, "keep"),
                decision(2, SemanticKind::Shot, 100, 200, 100, 220, 0.8, "reject"),
            ],
            duration_frames: 220,
        };

        let result = apply_decision_overrides(
            &plan,
            &[DecisionOverride::reject(
                SemanticObjectId::from_u64(2),
                Some("too weak".to_string()),
            )],
        );

        assert_eq!(result.plan.decisions.len(), 1);
        assert_eq!(result.plan.duration_frames, 100);
        assert_eq!(result.log.len(), 1);
        assert!(result.log[0].applied);
        assert_eq!(result.log[0].action, DecisionOverrideAction::Reject);
        assert!(result.log[0].after.is_none());
    }

    #[test]
    fn decision_overrides_apply_requested_changes_and_sort() {
        let plan = EditPlan {
            decisions: vec![
                decision(1, SemanticKind::Shot, 0, 100, 100, 200, 0.9, "shot"),
                decision(2, SemanticKind::Dialogue, 100, 200, 0, 100, 0.8, "line"),
            ],
            duration_frames: 200,
        };
        let mut change = DecisionOverride::request_change(SemanticObjectId::from_u64(1));
        change.new_label = Some("trimmed shot".to_string());
        change.new_source_range = Some(FrameRange::new(10, 70));
        change.new_timeline_range = Some(FrameRange::new(40, 100));
        change.new_score = Some(1.2);

        let result = apply_decision_overrides(&plan, &[change]);
        assert_eq!(
            result.plan.decisions[0].object_id,
            SemanticObjectId::from_u64(2)
        );
        let changed = result
            .plan
            .decisions
            .iter()
            .find(|d| d.object_id == SemanticObjectId::from_u64(1))
            .unwrap();
        assert_eq!(changed.label, "trimmed shot");
        assert_eq!(changed.source_range, FrameRange::new(10, 70));
        assert_eq!(changed.timeline_range, FrameRange::new(40, 100));
        assert_eq!(changed.score, 1.0);
        assert_eq!(result.plan.duration_frames, 100);
        assert_eq!(result.log[0].before.as_ref().unwrap().label, "shot");
        assert_eq!(result.log[0].after.as_ref().unwrap().label, "trimmed shot");
    }

    #[test]
    fn decision_overrides_log_approvals_and_unknown_objects() {
        let plan = EditPlan {
            decisions: vec![decision(1, SemanticKind::Shot, 0, 100, 0, 100, 0.9, "shot")],
            duration_frames: 100,
        };

        let result = apply_decision_overrides(
            &plan,
            &[
                DecisionOverride::approve(SemanticObjectId::from_u64(1), None::<String>),
                DecisionOverride::reject(
                    SemanticObjectId::from_u64(99),
                    Some("not present".to_string()),
                ),
            ],
        );

        assert_eq!(result.plan, plan);
        assert_eq!(result.log.len(), 2);
        assert!(result.log[0].applied);
        assert_eq!(result.log[0].action, DecisionOverrideAction::Approve);
        assert!(!result.log[1].applied);
        assert!(result.log[1].before.is_none());
    }

    #[test]
    fn semantic_plan_package_roundtrips_json_with_replay_metadata() {
        let plan = EditPlan {
            decisions: vec![decision(1, SemanticKind::Shot, 0, 100, 0, 100, 0.9, "shot")],
            duration_frames: 100,
        };
        let issues = diagnose_edit_plan(&plan, PlanDiagnosticsConfig::default());
        let prerenders = prerender_requests_for_issues(&issues, &plan);
        let override_result = apply_decision_overrides(
            &plan,
            &[DecisionOverride::approve(
                SemanticObjectId::from_u64(1),
                Some("good".to_string()),
            )],
        );

        let mut contribution = PlanAgentContribution::new("agent-cut-1", "rough_cut").complete();
        contribution.model = Some("local-planner-v1".to_string());
        contribution.input_objects = vec![SemanticObjectId::from_u64(1)];
        contribution.output_objects = vec![SemanticObjectId::from_u64(1)];

        let trace = PlanningTraceEvent::new(PlanningTraceStage::EditPlan, "selected top shot")
            .with_related_objects(vec![SemanticObjectId::from_u64(1)])
            .with_metadata(serde_json::json!({ "candidate_count": 1 }));

        let package = SemanticPlanPackage::new(Vec::new(), plan, issues, prerenders)
            .with_override_log(override_result.log)
            .with_agent_contribution(contribution)
            .with_trace_event(trace);
        let json = serde_json::to_string(&package).unwrap();
        let back: SemanticPlanPackage = serde_json::from_str(&json).unwrap();

        assert_eq!(back.schema_version, 1);
        assert_eq!(back.edit_plan.duration_frames, 100);
        assert_eq!(back.override_log.len(), 1);
        assert_eq!(back.override_log[0].action, DecisionOverrideAction::Approve);
        assert_eq!(back.agent_contributions.len(), 1);
        assert_eq!(back.agent_contributions[0].agent_id, "agent-cut-1");
        assert_eq!(back.trace.len(), 1);
        assert_eq!(back.trace[0].stage, PlanningTraceStage::EditPlan);
        assert_eq!(back.trace[0].metadata["candidate_count"], 1);

        let mut legacy_json: serde_json::Value = serde_json::from_str(&json).unwrap();
        legacy_json.as_object_mut().unwrap().remove("agent_contributions");
        legacy_json.as_object_mut().unwrap().remove("trace");
        let legacy_back: SemanticPlanPackage = serde_json::from_value(legacy_json).unwrap();
        assert!(legacy_back.agent_contributions.is_empty());
        assert!(legacy_back.trace.is_empty());
    }

    fn decision(
        id: u64,
        kind: SemanticKind,
        source_start: i64,
        source_end: i64,
        timeline_start: i64,
        timeline_end: i64,
        score: f32,
        label: &str,
    ) -> EditDecision {
        EditDecision {
            object_id: SemanticObjectId::from_u64(id),
            source_asset_id: AssetId::from_u64(1),
            source_kind: kind,
            source_range: FrameRange::new(source_start, source_end),
            timeline_range: FrameRange::new(timeline_start, timeline_end),
            label: label.to_string(),
            score,
            transition: TransitionSuggestion::Cut,
        }
    }
}
