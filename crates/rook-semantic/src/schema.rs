//! Semantic object schema — the normalized shape every analysis model
//! outputs to (Foundation step 1).
//!
//! One [`SemanticObject`] describes one detected thing inside one source
//! clip: a shot, a person appearance, an action, a dialogue line, an audio
//! event, an emotion span, a location span, or a generated asset.  All
//! model-specific payloads go in `attributes`; the typed fields are the
//! contract agents rely on.

use serde::{Deserialize, Serialize};

use crate::embedding::EmbeddingRef;
use crate::ids::{AnalysisPassId, SemanticObjectId};
use rook_core::AssetId;

/// Bumped on breaking changes to the sidecar / object shape.
pub const SCHEMA_VERSION: u32 = 1;

/// What kind of thing a semantic object describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticKind {
    /// A continuous camera shot (scene-detection boundary to boundary).
    Shot,
    /// A person (face-cluster identity) visible in a frame range.
    Person,
    /// A detected object (object-detection class) visible in a frame range.
    Object,
    /// A recognized action or activity.
    Action,
    /// A spoken dialogue segment (STT output).
    Dialogue,
    /// A non-speech audio event (music, applause, silence, impact…).
    AudioEvent,
    /// An emotion span (from face / voice / text analysis).
    Emotion,
    /// A recognized location or setting.
    Location,
    /// AI-generated material (inpaint, extension, synthetic b-roll).
    Generated,
}

/// Inclusive-start, exclusive-end frame range in the **source clip**'s
/// native frame numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRange {
    pub start_frame: i64,
    pub end_frame: i64,
}

impl FrameRange {
    pub fn new(start_frame: i64, end_frame: i64) -> Self {
        Self {
            start_frame,
            end_frame,
        }
    }

    pub fn duration(&self) -> i64 {
        (self.end_frame - self.start_frame).max(0)
    }

    pub fn contains_frame(&self, frame: i64) -> bool {
        frame >= self.start_frame && frame < self.end_frame
    }

    pub fn overlaps(&self, other: &FrameRange) -> bool {
        self.start_frame < other.end_frame && other.start_frame < self.end_frame
    }
}

/// How two semantic objects relate (edges in the event graph).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    /// Target starts after this object ends (temporal succession).
    Precedes,
    /// Frame ranges overlap in the same clip.
    Overlaps,
    /// Same identity / entity across clips (e.g. same face cluster).
    SameEntity,
    /// This object plausibly causes the target (door opens → person enters).
    Causes,
    /// Visual / spatial continuity suitable for cutting between.
    Continuity,
    /// This object was derived from the target (generated from, cropped from).
    DerivedFrom,
}

/// A typed, directed link from one semantic object to another.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Relation {
    pub kind: RelationKind,
    pub target: SemanticObjectId,
    /// Model confidence in the relation itself, 0.0–1.0.
    #[serde(default = "default_confidence")]
    pub confidence: f32,
}

fn default_confidence() -> f32 {
    1.0
}

/// One detected semantic thing inside one source clip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticObject {
    pub id: SemanticObjectId,
    pub kind: SemanticKind,
    /// The original (full-resolution) asset this was detected in.  Analysis
    /// runs on the proxy, but frame ranges map 1:1 back to the source.
    pub source_asset_id: AssetId,
    pub range: FrameRange,
    /// Range expressed in seconds, fps-independent (for audio-aligned
    /// models and cross-fps reasoning).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_s: Option<(f64, f64)>,
    /// Short human/agent-readable label ("wide shot", "Alice", "applause").
    pub label: String,
    /// Detection confidence, 0.0–1.0.
    pub confidence: f32,
    /// Which analysis pass produced this object (versioning contract:
    /// re-running that pass replaces exactly these objects).
    pub pass_id: AnalysisPassId,
    /// Model-specific structured payload (transcript text, bounding boxes,
    /// face-cluster id, color stats…).  Schema-free by design.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub attributes: serde_json::Value,
    /// Typed links to other objects, possibly in other sidecars.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<Relation>,
    /// Embedding vectors registered for this object.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub embeddings: Vec<EmbeddingRef>,
    /// Monotonic revision, bumped each time a re-analysis replaces the
    /// object while keeping its identity.
    #[serde(default)]
    pub revision: u32,
}

impl SemanticObject {
    /// Minimal constructor; fill optional fields after.
    pub fn new(
        kind: SemanticKind,
        source_asset_id: AssetId,
        range: FrameRange,
        label: impl Into<String>,
        confidence: f32,
        pass_id: AnalysisPassId,
    ) -> Self {
        Self {
            id: SemanticObjectId::next(),
            kind,
            source_asset_id,
            range,
            time_s: None,
            label: label.into(),
            confidence,
            pass_id,
            attributes: serde_json::Value::Null,
            relations: Vec::new(),
            embeddings: Vec::new(),
            revision: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_range_overlap_and_contains() {
        let a = FrameRange::new(0, 100);
        let b = FrameRange::new(99, 200);
        let c = FrameRange::new(100, 200);
        assert!(a.overlaps(&b));
        assert!(!a.overlaps(&c)); // end is exclusive
        assert!(a.contains_frame(0));
        assert!(!a.contains_frame(100));
        assert_eq!(a.duration(), 100);
    }

    #[test]
    fn object_roundtrips_json() {
        let obj = SemanticObject::new(
            SemanticKind::Dialogue,
            AssetId::from_u64(7),
            FrameRange::new(24, 96),
            "hello world",
            0.93,
            AnalysisPassId::next(),
        );
        let json = serde_json::to_string(&obj).unwrap();
        let back: SemanticObject = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, obj.id);
        assert_eq!(back.kind, SemanticKind::Dialogue);
        assert_eq!(back.range, obj.range);
    }
}
