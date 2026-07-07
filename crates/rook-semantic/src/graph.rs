//! Temporal event graph (Reasoning step 7 foundation).
//!
//! Nodes are semantic objects (possibly from many sidecars / assets);
//! edges are typed [`RelationKind`] links.  Explicit relations stored on
//! objects become edges directly; temporal succession and overlap edges
//! within one asset are derived from frame ranges at build time, so most
//! analysis models never need to emit relations themselves.

use std::collections::HashMap;

use crate::ids::SemanticObjectId;
use crate::schema::{RelationKind, SemanticKind, SemanticObject};
use crate::sidecar::SemanticSidecar;
use rook_core::AssetId;

/// Lightweight node view — graph does not own full objects, it indexes
/// the fields agents traverse on.
#[derive(Debug, Clone)]
pub struct EventNode {
    pub id: SemanticObjectId,
    pub kind: SemanticKind,
    pub asset_id: AssetId,
    pub start_frame: i64,
    pub end_frame: i64,
    pub label: String,
    pub confidence: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EventEdge {
    pub from: SemanticObjectId,
    pub to: SemanticObjectId,
    pub kind: EdgeKind,
    pub confidence: f32,
}

/// Edge type: either copied from an explicit object relation or derived
/// from frame geometry at build time.
pub type EdgeKind = RelationKind;

/// Directed multigraph over semantic objects.
#[derive(Debug, Default)]
pub struct EventGraph {
    nodes: HashMap<SemanticObjectId, EventNode>,
    edges: Vec<EventEdge>,
    /// Adjacency: node → indices into `edges` where node is `from`.
    out_edges: HashMap<SemanticObjectId, Vec<usize>>,
}

impl EventGraph {
    /// Build a graph from any number of sidecars.
    ///
    /// Adds every object as a node, copies explicit relations as edges
    /// (skipping dangling targets), then derives `Precedes` edges between
    /// consecutive same-kind objects and `Overlaps` edges between
    /// overlapping objects within each asset.
    pub fn build(sidecars: &[&SemanticSidecar]) -> Self {
        let mut g = EventGraph::default();
        for sc in sidecars {
            for obj in &sc.objects {
                g.add_node(obj);
            }
        }
        for sc in sidecars {
            for obj in &sc.objects {
                for rel in &obj.relations {
                    g.add_edge(obj.id, rel.target, rel.kind, rel.confidence);
                }
            }
            g.derive_temporal_edges(&sc.objects);
        }
        g
    }

    fn add_node(&mut self, obj: &SemanticObject) {
        self.nodes.insert(
            obj.id,
            EventNode {
                id: obj.id,
                kind: obj.kind,
                asset_id: obj.source_asset_id,
                start_frame: obj.range.start_frame,
                end_frame: obj.range.end_frame,
                label: obj.label.clone(),
                confidence: obj.confidence,
            },
        );
    }

    /// Add an edge; ignored when either endpoint is missing.
    pub fn add_edge(
        &mut self,
        from: SemanticObjectId,
        to: SemanticObjectId,
        kind: EdgeKind,
        confidence: f32,
    ) -> bool {
        if !self.nodes.contains_key(&from) || !self.nodes.contains_key(&to) {
            return false;
        }
        let idx = self.edges.len();
        self.edges.push(EventEdge {
            from,
            to,
            kind,
            confidence,
        });
        self.out_edges.entry(from).or_default().push(idx);
        true
    }

    /// Derive `Precedes` (consecutive same-kind) and `Overlaps` edges from
    /// frame geometry within one asset's object list.
    fn derive_temporal_edges(&mut self, objects: &[SemanticObject]) {
        let mut sorted: Vec<&SemanticObject> = objects.iter().collect();
        sorted.sort_by_key(|o| (o.range.start_frame, o.range.end_frame));

        for (i, a) in sorted.iter().enumerate() {
            for b in sorted.iter().skip(i + 1) {
                if a.range.overlaps(&b.range) {
                    if a.id != b.id {
                        self.add_edge(a.id, b.id, RelationKind::Overlaps, 1.0);
                    }
                } else if a.kind == b.kind {
                    // First same-kind successor after `a` ends.
                    self.add_edge(a.id, b.id, RelationKind::Precedes, 1.0);
                    break;
                }
            }
        }
    }

    pub fn node(&self, id: SemanticObjectId) -> Option<&EventNode> {
        self.nodes.get(&id)
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub fn nodes(&self) -> impl Iterator<Item = &EventNode> {
        self.nodes.values()
    }

    pub fn edges(&self) -> &[EventEdge] {
        &self.edges
    }

    /// Outgoing edges from a node, optionally filtered by kind.
    pub fn edges_from(&self, id: SemanticObjectId, kind: Option<EdgeKind>) -> Vec<&EventEdge> {
        self.out_edges
            .get(&id)
            .map(|idxs| {
                idxs.iter()
                    .map(|&i| &self.edges[i])
                    .filter(|e| kind.is_none_or(|k| e.kind == k))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Nodes of one kind sorted by (asset, start frame) — the scan order
    /// planning agents walk when assembling a rough cut.
    pub fn nodes_of_kind(&self, kind: SemanticKind) -> Vec<&EventNode> {
        let mut v: Vec<&EventNode> = self.nodes.values().filter(|n| n.kind == kind).collect();
        v.sort_by_key(|n| (n.asset_id.0, n.start_frame, n.end_frame));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::AnalysisPassId;
    use crate::schema::{FrameRange, Relation};
    use crate::sidecar::{AnalysisKind, AnalysisPass};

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

    fn obj(kind: SemanticKind, start: i64, end: i64) -> SemanticObject {
        SemanticObject::new(
            kind,
            AssetId::from_u64(1),
            FrameRange::new(start, end),
            "x",
            0.9,
            AnalysisPassId::nil(),
        )
    }

    #[test]
    fn derives_precedes_and_overlaps() {
        let shot_a = obj(SemanticKind::Shot, 0, 100);
        let shot_b = obj(SemanticKind::Shot, 100, 200);
        let dialogue = obj(SemanticKind::Dialogue, 50, 150);
        let (a_id, b_id, d_id) = (shot_a.id, shot_b.id, dialogue.id);

        let sc = sidecar_with(vec![shot_a, shot_b, dialogue]);
        let g = EventGraph::build(&[&sc]);

        assert_eq!(g.node_count(), 3);
        let prec = g.edges_from(a_id, Some(RelationKind::Precedes));
        assert_eq!(prec.len(), 1);
        assert_eq!(prec[0].to, b_id);

        let over = g.edges_from(a_id, Some(RelationKind::Overlaps));
        assert_eq!(over.len(), 1);
        assert_eq!(over[0].to, d_id);
    }

    #[test]
    fn explicit_relations_become_edges() {
        let mut a = obj(SemanticKind::Person, 0, 50);
        let b = obj(SemanticKind::Person, 200, 250);
        a.relations.push(Relation {
            kind: RelationKind::SameEntity,
            target: b.id,
            confidence: 0.8,
        });
        let (a_id, b_id) = (a.id, b.id);

        let sc = sidecar_with(vec![a, b]);
        let g = EventGraph::build(&[&sc]);
        let same = g.edges_from(a_id, Some(RelationKind::SameEntity));
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].to, b_id);
        assert_eq!(same[0].confidence, 0.8);
    }

    #[test]
    fn nodes_of_kind_sorted() {
        let s1 = obj(SemanticKind::Shot, 100, 200);
        let s2 = obj(SemanticKind::Shot, 0, 100);
        let sc = sidecar_with(vec![s1, s2]);
        let g = EventGraph::build(&[&sc]);
        let shots = g.nodes_of_kind(SemanticKind::Shot);
        assert_eq!(shots.len(), 2);
        assert!(shots[0].start_frame < shots[1].start_frame);
    }
}
