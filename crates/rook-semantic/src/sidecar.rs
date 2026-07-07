//! `.rookmeta` sidecars — one JSON file per source asset holding its
//! semantic objects and analysis history (Foundation steps 2, 4, 6).
//!
//! The sidecar lives next to the proxy (`<proxy>.rookmeta`) and is the
//! single source of truth all models merge into.  Versioning contract:
//! every object records the [`AnalysisPass`] that produced it, and
//! [`SemanticSidecar::merge_pass`] replaces only the objects owned by the
//! re-run pass kind — partial re-analysis never touches other models'
//! output and never requires reprocessing media.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ids::{AnalysisPassId, SemanticObjectId};
use crate::schema::{FrameRange, SCHEMA_VERSION, SemanticKind, SemanticObject};
use rook_core::AssetId;
use rook_core::asset::FileFingerprint;

/// Sidecar file extension, appended to the proxy filename.
pub const SIDECAR_EXT: &str = "rookmeta";

#[derive(Debug, Error)]
pub enum SidecarError {
    #[error("io error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parse error in {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("schema version {found} newer than supported {supported} in {path}")]
    SchemaTooNew {
        found: u32,
        supported: u32,
        path: PathBuf,
    },
}

/// Which analysis family a pass belongs to.  One sidecar holds at most one
/// *current* pass per kind; re-running a kind supersedes its predecessor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisKind {
    SpeechToText,
    SceneDetection,
    ObjectDetection,
    ActionRecognition,
    FaceClustering,
    EmotionAnalysis,
    AudioEvents,
    Embeddings,
}

/// One completed run of one analysis model over this asset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisPass {
    pub id: AnalysisPassId,
    pub kind: AnalysisKind,
    /// Model identifier ("whisper-large-v3", "yolo11m", …).
    pub model: String,
    /// Model/weights version string for cache-invalidation decisions.
    pub model_version: String,
    /// Completion time, RFC 3339 UTC.
    pub completed_at: chrono::DateTime<chrono::Utc>,
}

/// Per-asset semantic sidecar — the merge target for all analysis output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticSidecar {
    pub schema_version: u32,
    pub asset_id: AssetId,
    /// Path of the source (full-res) media at analysis time.
    pub source_path: String,
    /// Fingerprint of the source media when analysis ran; mismatch means
    /// every pass is stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fingerprint: Option<FileFingerprint>,
    /// Current pass per analysis kind (superseded passes are dropped along
    /// with their objects).
    #[serde(default)]
    pub passes: Vec<AnalysisPass>,
    #[serde(default)]
    pub objects: Vec<SemanticObject>,
}

impl SemanticSidecar {
    pub fn new(asset_id: AssetId, source_path: impl Into<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            asset_id,
            source_path: source_path.into(),
            source_fingerprint: None,
            passes: Vec::new(),
            objects: Vec::new(),
        }
    }

    /// Sidecar path for a given proxy file: `clip_proxy.mp4` →
    /// `clip_proxy.mp4.rookmeta` (extension appended, not replaced, so two
    /// proxies differing only by container never collide).
    pub fn path_for_proxy(proxy_path: &Path) -> PathBuf {
        let mut os = proxy_path.as_os_str().to_owned();
        os.push(".");
        os.push(SIDECAR_EXT);
        PathBuf::from(os)
    }

    pub fn load(path: &Path) -> Result<Self, SidecarError> {
        let bytes = fs::read(path).map_err(|source| SidecarError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let sidecar: SemanticSidecar =
            serde_json::from_slice(&bytes).map_err(|source| SidecarError::Parse {
                path: path.to_path_buf(),
                source,
            })?;
        if sidecar.schema_version > SCHEMA_VERSION {
            return Err(SidecarError::SchemaTooNew {
                found: sidecar.schema_version,
                supported: SCHEMA_VERSION,
                path: path.to_path_buf(),
            });
        }
        Ok(sidecar)
    }

    /// Atomic save: write to `<path>.tmp`, then rename over the target so a
    /// crash mid-write never leaves a truncated sidecar.
    pub fn save(&self, path: &Path) -> Result<(), SidecarError> {
        let io = |source| SidecarError::Io {
            path: path.to_path_buf(),
            source,
        };
        let json = serde_json::to_vec_pretty(self).map_err(|source| SidecarError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        let tmp = path.with_extension(format!("{SIDECAR_EXT}.tmp"));
        fs::write(&tmp, json).map_err(io)?;
        fs::rename(&tmp, path).map_err(io)?;
        Ok(())
    }

    /// True when the recorded fingerprint no longer matches the media —
    /// all passes should be re-queued.
    pub fn is_stale(&self, current: &FileFingerprint) -> bool {
        match &self.source_fingerprint {
            Some(fp) => fp.size != current.size || fp.mtime_ns != current.mtime_ns,
            None => true,
        }
    }

    /// Merge one completed analysis pass (versioning contract).
    ///
    /// Removes the previous pass of the same kind and every object it
    /// produced, then appends the new pass and objects.  Objects from other
    /// kinds keep their ids, relations, and embeddings untouched.  Returns
    /// the number of replaced objects.
    pub fn merge_pass(&mut self, pass: AnalysisPass, mut objects: Vec<SemanticObject>) -> usize {
        let superseded: Vec<AnalysisPassId> = self
            .passes
            .iter()
            .filter(|p| p.kind == pass.kind)
            .map(|p| p.id)
            .collect();

        // Carry identity forward: a new object whose kind + range matches a
        // superseded one keeps the old id and bumps revision, so relations
        // pointing at it from other passes stay valid.
        let mut replaced: HashMap<(SemanticKind, i64, i64), (SemanticObjectId, u32)> = self
            .objects
            .iter()
            .filter(|o| superseded.contains(&o.pass_id))
            .map(|o| {
                (
                    (o.kind, o.range.start_frame, o.range.end_frame),
                    (o.id, o.revision),
                )
            })
            .collect();

        let removed = self.objects.len();
        self.objects.retain(|o| !superseded.contains(&o.pass_id));
        let removed = removed - self.objects.len();
        self.passes.retain(|p| p.kind != pass.kind);

        for obj in &mut objects {
            obj.pass_id = pass.id;
            if let Some((old_id, old_rev)) =
                replaced.remove(&(obj.kind, obj.range.start_frame, obj.range.end_frame))
            {
                obj.id = old_id;
                obj.revision = old_rev + 1;
            }
        }
        self.objects.append(&mut objects);
        self.passes.push(pass);
        removed
    }

    /// All objects whose range overlaps the query range (frame-range event
    /// index, Foundation step 2).
    pub fn objects_in_range(&self, range: FrameRange) -> Vec<&SemanticObject> {
        self.objects
            .iter()
            .filter(|o| o.range.overlaps(&range))
            .collect()
    }

    /// All objects covering one frame.
    pub fn objects_at_frame(&self, frame: i64) -> Vec<&SemanticObject> {
        self.objects
            .iter()
            .filter(|o| o.range.contains_frame(frame))
            .collect()
    }

    pub fn objects_of_kind(&self, kind: SemanticKind) -> Vec<&SemanticObject> {
        self.objects.iter().filter(|o| o.kind == kind).collect()
    }

    pub fn object(&self, id: SemanticObjectId) -> Option<&SemanticObject> {
        self.objects.iter().find(|o| o.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::SemanticObject;

    fn pass(kind: AnalysisKind, model: &str) -> AnalysisPass {
        AnalysisPass {
            id: AnalysisPassId::next(),
            kind,
            model: model.into(),
            model_version: "1.0".into(),
            completed_at: chrono::Utc::now(),
        }
    }

    fn obj(kind: SemanticKind, start: i64, end: i64, label: &str) -> SemanticObject {
        SemanticObject::new(
            kind,
            AssetId::from_u64(1),
            FrameRange::new(start, end),
            label,
            0.9,
            AnalysisPassId::nil(),
        )
    }

    #[test]
    fn merge_pass_replaces_only_same_kind() {
        let mut sc = SemanticSidecar::new(AssetId::from_u64(1), "/media/a.mp4");
        sc.merge_pass(
            pass(AnalysisKind::SceneDetection, "scenecut"),
            vec![obj(SemanticKind::Shot, 0, 100, "shot 1")],
        );
        sc.merge_pass(
            pass(AnalysisKind::SpeechToText, "whisper"),
            vec![obj(SemanticKind::Dialogue, 10, 50, "hello")],
        );
        assert_eq!(sc.objects.len(), 2);
        assert_eq!(sc.passes.len(), 2);

        let shot_id = sc.objects_of_kind(SemanticKind::Shot)[0].id;

        // Re-run scene detection: shot replaced (same identity), dialogue kept.
        let removed = sc.merge_pass(
            pass(AnalysisKind::SceneDetection, "scenecut-v2"),
            vec![obj(SemanticKind::Shot, 0, 100, "shot 1 improved")],
        );
        assert_eq!(removed, 1);
        assert_eq!(sc.objects.len(), 2);
        assert_eq!(sc.passes.len(), 2);
        let shot = sc.objects_of_kind(SemanticKind::Shot)[0];
        assert_eq!(shot.id, shot_id, "matching range keeps identity");
        assert_eq!(shot.revision, 1);
        assert_eq!(sc.objects_of_kind(SemanticKind::Dialogue).len(), 1);
    }

    #[test]
    fn range_queries() {
        let mut sc = SemanticSidecar::new(AssetId::from_u64(1), "/media/a.mp4");
        sc.merge_pass(
            pass(AnalysisKind::SceneDetection, "scenecut"),
            vec![
                obj(SemanticKind::Shot, 0, 100, "a"),
                obj(SemanticKind::Shot, 100, 200, "b"),
            ],
        );
        assert_eq!(sc.objects_in_range(FrameRange::new(90, 110)).len(), 2);
        assert_eq!(sc.objects_at_frame(100).len(), 1);
        assert_eq!(sc.objects_at_frame(100)[0].label, "b");
    }

    #[test]
    fn save_load_roundtrip_and_staleness() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = dir.path().join("clip_proxy.mp4");
        let path = SemanticSidecar::path_for_proxy(&proxy);
        assert!(path.to_string_lossy().ends_with("clip_proxy.mp4.rookmeta"));

        let mut sc = SemanticSidecar::new(AssetId::from_u64(9), "/media/a.mp4");
        sc.source_fingerprint = Some(FileFingerprint {
            size: 10,
            mtime_ns: 20,
        });
        sc.merge_pass(
            pass(AnalysisKind::SpeechToText, "whisper"),
            vec![obj(SemanticKind::Dialogue, 0, 10, "hi")],
        );
        sc.save(&path).unwrap();

        let back = SemanticSidecar::load(&path).unwrap();
        assert_eq!(back.asset_id, sc.asset_id);
        assert_eq!(back.objects.len(), 1);
        assert!(!back.is_stale(&FileFingerprint {
            size: 10,
            mtime_ns: 20
        }));
        assert!(back.is_stale(&FileFingerprint {
            size: 11,
            mtime_ns: 20
        }));
    }
}
