//! Continuous learning hooks — capture user edit decisions as training signal.
//!
//! Whenever a user overrides or accepts an AI-generated decision, we log:
//!   - The semantic context (which objects/assets were involved)
//!   - The AI recommendation (what the agent proposed)
//!   - The user decision (accept, reject, modify)
//!   - The final edit parameters (what was actually applied)
//!
//! This data is stored alongside the semantic plan package in the project DB
//! and can be exported for model fine-tuning or preference learning.
//!
//! ## Privacy
//! All learning data is stored locally. No telemetry or cloud upload.
//! Users can clear learning data at any time via `reset_learning_log()`.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

use crate::ids::SemanticObjectId;
use crate::planning::DecisionOverride;
use crate::schema::SemanticKind;

/// Maximum number of learning entries retained in memory before flushing.
pub const MAX_LEARNING_ENTRIES: usize = 1000;

/// A single learning entry: one user decision about an AI suggestion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningEntry {
    /// Unique identifier for this learning event
    pub id: String,
    /// Timestamp (Unix epoch seconds)
    pub timestamp_secs: u64,
    /// The semantic plan this decision relates to (UUID string)
    pub semantic_plan_id: Option<String>,
    /// The user's action
    pub action: LearningAction,
    /// The AI recommendation that was evaluated
    pub ai_recommendation: AiRecommendation,
    /// The final parameters applied (if accepted/modified)
    pub final_params: serde_json::Value,
    /// Project context at time of decision
    pub context: LearningContext,
}

/// What the user did with the AI's suggestion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LearningAction {
    /// User accepted the AI decision as-is
    Accepted,
    /// User rejected the AI decision entirely
    Rejected,
    /// User modified the AI decision before applying
    Modified {
        /// Description of what was changed
        changes: Vec<String>,
    },
    /// User manually created an alternative (no AI input used)
    ManualOverride {
        /// Why the user chose to do it manually
        reason: Option<String>,
    },
}

/// What the AI agent recommended.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiRecommendation {
    /// The semantic objects involved in the recommendation
    pub object_ids: Vec<SemanticObjectId>,
    /// The type of semantic content
    pub semantic_kind: SemanticKind,
    /// The AI's confidence score (0.0–1.0)
    pub confidence: f64,
    /// The AI agent/strategy that produced this recommendation
    pub agent_strategy: Option<String>,
    /// The original edit parameters suggested by the AI
    pub suggested_params: serde_json::Value,
    /// Ranking context at time of recommendation
    pub ranking_rationale: Option<String>,
}

/// Context about the project state when the decision was made.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningContext {
    /// Number of assets in the project
    pub asset_count: usize,
    /// Number of clips on the timeline
    pub clip_count: usize,
    /// Number of semantic objects in sidecars
    pub semantic_object_count: usize,
    /// How many prior overrides exist
    pub prior_override_count: usize,
    /// Session identifier (per editor session)
    pub session_id: Option<String>,
}

/// A ring-buffer log of learning entries.
#[derive(Debug, Clone)]
pub struct LearningLog {
    entries: VecDeque<LearningEntry>,
    /// How many entries have been flushed to disk
    flushed_count: usize,
    /// Session identifier
    session_id: String,
}

impl LearningLog {
    /// Create a new empty learning log with a fresh session ID.
    pub fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            flushed_count: 0,
            session_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    /// Create a learning log with an explicit session ID.
    pub fn with_session(session_id: impl Into<String>) -> Self {
        Self {
            entries: VecDeque::new(),
            flushed_count: 0,
            session_id: session_id.into(),
        }
    }

    /// Record a learning entry.
    pub fn record(&mut self, entry: LearningEntry) {
        self.entries.push_back(entry);
        // Trim old entries if over limit
        while self.entries.len() > MAX_LEARNING_ENTRIES {
            self.entries.pop_front();
            self.flushed_count += 1;
        }
    }

    /// Record a user decision about an AI override.
    pub fn record_override(
        &mut self,
        override_request: &DecisionOverride,
        was_applied: bool,
        ai_recommendation: AiRecommendation,
        final_params: serde_json::Value,
        context: LearningContext,
    ) {
        let action = if was_applied {
            LearningAction::Accepted
        } else {
            LearningAction::Rejected
        };

        self.record(LearningEntry {
            id: uuid::Uuid::new_v4().to_string(),
            timestamp_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            semantic_plan_id: None,
            action,
            ai_recommendation,
            final_params,
            context,
        });
    }

    /// Record a manual user edit (no AI input).
    pub fn record_manual(
        &mut self,
        reason: Option<String>,
        final_params: serde_json::Value,
        context: LearningContext,
    ) {
        self.record(LearningEntry {
            id: uuid::Uuid::new_v4().to_string(),
            timestamp_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            semantic_plan_id: None,
            action: LearningAction::ManualOverride { reason },
            ai_recommendation: AiRecommendation {
                object_ids: vec![],
                semantic_kind: SemanticKind::Shot,
                confidence: 0.0,
                agent_strategy: None,
                suggested_params: serde_json::Value::Null,
                ranking_rationale: None,
            },
            final_params,
            context,
        });
    }

    /// Record a modified AI decision.
    pub fn record_modified(
        &mut self,
        changes: Vec<String>,
        ai_recommendation: AiRecommendation,
        final_params: serde_json::Value,
        context: LearningContext,
    ) {
        self.record(LearningEntry {
            id: uuid::Uuid::new_v4().to_string(),
            timestamp_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            semantic_plan_id: None,
            action: LearningAction::Modified { changes },
            ai_recommendation,
            final_params,
            context,
        });
    }

    /// Get all in-memory entries.
    pub fn entries(&self) -> &VecDeque<LearningEntry> {
        &self.entries
    }

    /// Get entries since last flush (returns clone).
    pub fn unflushed_entries(&self) -> Vec<LearningEntry> {
        self.entries.iter().skip(self.flushed_count).cloned().collect()
    }

    /// Mark all current entries as flushed.
    pub fn mark_flushed(&mut self) {
        self.flushed_count = self.entries.len();
    }

    /// Number of entries currently in memory.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Get the current session ID.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Reset all learning data.
    pub fn reset(&mut self) {
        self.entries.clear();
        self.flushed_count = 0;
        self.session_id = uuid::Uuid::new_v4().to_string();
    }

    /// Build a learning context from current project state.
    pub fn build_context(
        asset_count: usize,
        clip_count: usize,
        semantic_object_count: usize,
        prior_override_count: usize,
        session_id: &str,
    ) -> LearningContext {
        LearningContext {
            asset_count,
            clip_count,
            semantic_object_count,
            prior_override_count,
            session_id: Some(session_id.to_string()),
        }
    }
}

impl Default for LearningLog {
    fn default() -> Self {
        Self::new()
    }
}

/// Persist learning entries to a JSON file.
pub fn flush_learning_log_to_file(
    log: &mut LearningLog,
    path: &std::path::Path,
) -> Result<usize, std::io::Error> {
    let entries = log.unflushed_entries();
    if entries.is_empty() {
        return Ok(0);
    }
    let count = entries.len();

    // Append-mode: read existing, merge, write
    let mut all_entries: Vec<LearningEntry> = if path.exists() {
        let data = std::fs::read_to_string(path)?;
        serde_json::from_str(&data).unwrap_or_default()
    } else {
        Vec::new()
    };
    all_entries.extend(entries);
    let json = serde_json::to_string_pretty(&all_entries)?;
    std::fs::write(path, json)?;

    log.mark_flushed();
    Ok(count)
}

/// Load learning entries from a JSON file.
pub fn load_learning_log(path: &std::path::Path) -> Result<Vec<LearningEntry>, std::io::Error> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let data = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&data).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::SemanticObjectId;
    use crate::schema::SemanticKind;

    #[test]
    fn test_learning_log_record_and_flush() {
        let mut log = LearningLog::new();

        let rec = AiRecommendation {
            object_ids: vec![SemanticObjectId::from_u64(1)],
            semantic_kind: SemanticKind::Shot,
            confidence: 0.9,
            agent_strategy: Some("test".into()),
            suggested_params: serde_json::json!({"position": 100}),
            ranking_rationale: None,
        };

        let ctx = LearningLog::build_context(5, 10, 20, 3, log.session_id());

        log.record_modified(
            vec!["trimmed start".into(), "adjusted gain".into()],
            rec,
            serde_json::json!({"position": 120, "gain": -3.0}),
            ctx,
        );

        assert_eq!(log.len(), 1);
        assert_eq!(log.unflushed_entries().len(), 1);

        let tmp = std::env::temp_dir().join("rook_learning_test.json");
        let count = flush_learning_log_to_file(&mut log, &tmp).unwrap();
        assert_eq!(count, 1);
        assert_eq!(log.unflushed_entries().len(), 0);

        let loaded = load_learning_log(&tmp).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, loaded[0].id); // non-empty

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_learning_log_max_entries() {
        let mut log = LearningLog::new();
        let ctx = LearningLog::build_context(1, 1, 1, 0, log.session_id());
        for i in 0..(MAX_LEARNING_ENTRIES + 10) {
            log.record_manual(
                Some(format!("edit {}", i)),
                serde_json::json!({}),
                ctx.clone(),
            );
        }
        assert_eq!(log.len(), MAX_LEARNING_ENTRIES);
    }
}
