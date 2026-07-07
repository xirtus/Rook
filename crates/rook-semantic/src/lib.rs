//! # Rook Semantic — the semantic object layer for AI-assisted editing.
//!
//! This crate implements the Foundation phase of the Semantic Object Event
//! Editing System: analysis model outputs are normalized into
//! [`SemanticObject`]s, persisted in versioned `.rookmeta` sidecars next to
//! each proxy, indexed by frame range and by embedding vector, and lifted
//! into a temporal [`EventGraph`] that agents reason over.
//!
//! Pipeline position: proxy media → **semantic objects** → **event graph**
//! → agent plan → prerender jobs → timeline.
//!
//! ## Design contracts
//!
//! * **Semantic object contract** — every object carries `id`, `kind`,
//!   `source_asset_id`, frame range, attributes, confidence, relations, and
//!   embedding references.
//! * **Versioning contract** — sidecars record which analysis pass (model +
//!   version) produced each object, so re-running one model replaces only
//!   its own objects and never forces full media reprocessing.
//! * **Crate boundary** — pure data + sidecar file I/O.  No FFmpeg, no GPU,
//!   no model inference; analysis runners live in `rook-jobs`.

pub mod embedding;
pub mod graph;
pub mod ids;
pub mod learning;
pub mod planning;
pub mod schema;
pub mod sidecar;

pub use embedding::{EmbeddingIndex, EmbeddingRef, Modality, SimilarityHit};
pub use graph::{EdgeKind, EventEdge, EventGraph, EventNode};
pub use ids::{AnalysisPassId, SemanticObjectId};
pub use learning::{
    AiRecommendation, LearningAction, LearningContext, LearningEntry, LearningLog,
    MAX_LEARNING_ENTRIES, flush_learning_log_to_file, load_learning_log,
};
pub use planning::{
    CandidateMoment, CandidateScore, DecisionOverride, DecisionOverrideAction, EditDecision,
    EditPlan, EditPlanConfig, OverrideApplyResult, OverrideLogEntry, PlanDiagnosticsConfig,
    PlanAgentContribution, PlanIssue, PlanIssueKind, PlanningTraceEvent, PlanningTraceStage,
    PrerenderJobKind, PrerenderRequest, RankingContext, RankingWeights, SemanticPlanBuildConfig,
    SemanticPlanPackage, TimelineInjectionConfig, TransitionSuggestion, apply_decision_overrides,
    build_semantic_plan_package, diagnose_edit_plan, edit_plan_command_list,
    edit_plan_to_timeline_commands, generate_initial_edit_plan, prerender_requests_for_issues,
    prioritize_prerender_requests, rank_candidates,
};
pub use schema::{
    FrameRange, Relation, RelationKind, SCHEMA_VERSION, SemanticKind, SemanticObject,
};
pub use sidecar::{AnalysisKind, AnalysisPass, SemanticSidecar, SidecarError};
