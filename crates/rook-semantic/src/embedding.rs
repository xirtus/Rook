//! Embedding references and a flat in-memory similarity index
//! (Foundation step 5).
//!
//! Vectors themselves are stored out-of-line in per-asset `.rookvec` files
//! (raw f32 LE, row-major) so sidecar JSON stays small; an [`EmbeddingRef`]
//! is the pointer.  The [`EmbeddingIndex`] holds loaded vectors and answers
//! cosine-similarity queries.  Flat scan is deliberate: tens of thousands
//! of objects per project search in well under a millisecond, and we avoid
//! an ANN dependency until profiles say otherwise.

use serde::{Deserialize, Serialize};

use crate::ids::SemanticObjectId;

/// Which sensory channel a vector encodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Visual,
    Audio,
    Text,
}

/// Pointer to one vector in an out-of-line vector file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingRef {
    pub modality: Modality,
    /// Embedding model identifier ("clip-vit-b32", "clap-htsat", …).
    pub model: String,
    /// Vector dimensionality.
    pub dim: u32,
    /// Row index inside the vector file for this asset + model.
    pub row: u64,
}

/// One similarity query result.
#[derive(Debug, Clone, PartialEq)]
pub struct SimilarityHit {
    pub object_id: SemanticObjectId,
    pub score: f32,
}

/// Flat cosine-similarity index over loaded vectors.
///
/// One index per (modality, model) pair — mixing models in one index is a
/// caller bug and `add` enforces the dimension.
#[derive(Debug, Default)]
pub struct EmbeddingIndex {
    dim: usize,
    ids: Vec<SemanticObjectId>,
    /// Row-major, L2-normalized at insert so query is a pure dot product.
    vectors: Vec<f32>,
}

impl EmbeddingIndex {
    pub fn new(dim: usize) -> Self {
        Self {
            dim,
            ids: Vec::new(),
            vectors: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Add a vector for an object.  Returns false (and stores nothing) on
    /// dimension mismatch or zero vector.
    pub fn add(&mut self, object_id: SemanticObjectId, vector: &[f32]) -> bool {
        if vector.len() != self.dim {
            return false;
        }
        let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm == 0.0 || !norm.is_finite() {
            return false;
        }
        self.ids.push(object_id);
        self.vectors.extend(vector.iter().map(|v| v / norm));
        true
    }

    /// Remove all vectors for an object (used when re-analysis replaces it).
    pub fn remove(&mut self, object_id: SemanticObjectId) {
        let dim = self.dim;
        let mut i = 0;
        while i < self.ids.len() {
            if self.ids[i] == object_id {
                self.ids.swap_remove(i);
                // Mirror swap_remove on the flat vector storage.
                let last = self.vectors.len() - dim;
                let dst = i * dim;
                if dst < last {
                    let (head, tail) = self.vectors.split_at_mut(last);
                    head[dst..dst + dim].copy_from_slice(&tail[..dim]);
                }
                self.vectors.truncate(last);
            } else {
                i += 1;
            }
        }
    }

    /// Top-k nearest by cosine similarity.  Query need not be normalized.
    pub fn search(&self, query: &[f32], k: usize) -> Vec<SimilarityHit> {
        if query.len() != self.dim || k == 0 || self.ids.is_empty() {
            return Vec::new();
        }
        let qnorm = query.iter().map(|v| v * v).sum::<f32>().sqrt();
        if qnorm == 0.0 || !qnorm.is_finite() {
            return Vec::new();
        }
        let mut hits: Vec<SimilarityHit> = self
            .ids
            .iter()
            .enumerate()
            .map(|(i, &object_id)| {
                let row = &self.vectors[i * self.dim..(i + 1) * self.dim];
                let dot: f32 = row.iter().zip(query).map(|(a, b)| a * b).sum();
                SimilarityHit {
                    object_id,
                    score: dot / qnorm,
                }
            })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(k);
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_ranks_by_cosine() {
        let mut idx = EmbeddingIndex::new(3);
        let a = SemanticObjectId::from_u64(1);
        let b = SemanticObjectId::from_u64(2);
        let c = SemanticObjectId::from_u64(3);
        assert!(idx.add(a, &[1.0, 0.0, 0.0]));
        assert!(idx.add(b, &[0.0, 1.0, 0.0]));
        assert!(idx.add(c, &[0.7, 0.7, 0.0]));

        let hits = idx.search(&[1.0, 0.1, 0.0], 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].object_id, a);
        assert_eq!(hits[1].object_id, c);
    }

    #[test]
    fn rejects_bad_vectors_and_removes() {
        let mut idx = EmbeddingIndex::new(2);
        let a = SemanticObjectId::from_u64(1);
        assert!(!idx.add(a, &[1.0])); // wrong dim
        assert!(!idx.add(a, &[0.0, 0.0])); // zero vector
        assert!(idx.add(a, &[1.0, 0.0]));
        let b = SemanticObjectId::from_u64(2);
        assert!(idx.add(b, &[0.0, 1.0]));
        idx.remove(a);
        assert_eq!(idx.len(), 1);
        let hits = idx.search(&[1.0, 1.0], 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].object_id, b);
    }
}
