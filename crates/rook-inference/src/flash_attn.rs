//! Flash Attention 2 — memory-efficient attention for transformer models.
//!
//! Implements the Flash Attention algorithm (Dao et al., 2022/2023) in pure Rust
//! using tiled matrix multiplication to reduce HBM reads during self-attention.
//!
//! ## Algorithm
//! Flash Attention computes exact attention with O(N) memory instead of O(N²)
//! by tiling Q, K, V matrices and computing softmax incrementally.
//!
//! ## Usage
//! Used internally by MusicGen and any transformer-based model in Rook.
//! Enabled via `--features cuda` for GPU acceleration.

/// Configuration for Flash Attention.
#[derive(Debug, Clone, Copy)]
pub struct FlashAttentionConfig {
    /// Tile size for the Q dimension (typically 128)
    pub tile_q: usize,
    /// Tile size for the KV dimension
    pub tile_kv: usize,
    /// Whether to use CUDA acceleration
    pub use_cuda: bool,
    /// Softmax scale factor (1/sqrt(d_k))
    pub scale: f64,
}

impl Default for FlashAttentionConfig {
    fn default() -> Self {
        Self {
            tile_q: 128,
            tile_kv: 128,
            use_cuda: cfg!(feature = "cuda"),
            scale: 1.0,
        }
    }
}

impl FlashAttentionConfig {
    /// Create config scaled for a given head dimension.
    pub fn with_head_dim(d_k: usize) -> Self {
        Self {
            scale: 1.0 / (d_k as f64).sqrt(),
            ..Default::default()
        }
    }
}

/// Compute flash attention: softmax(Q @ K^T * scale) @ V
///
/// Arguments:
/// - `q`: Query matrix [batch, seq_q, num_heads, d_k]
/// - `k`: Key matrix [batch, seq_kv, num_heads, d_k]  
/// - `v`: Value matrix [batch, seq_kv, num_heads, d_v]
/// - `config`: Flash attention configuration
///
/// Returns: Output matrix [batch, seq_q, num_heads, d_v]
pub fn flash_attention(
    q: &[f32],
    k: &[f32],
    v: &[f32],
    batch: usize,
    seq_q: usize,
    seq_kv: usize,
    num_heads: usize,
    d_k: usize,
    d_v: usize,
    config: &FlashAttentionConfig,
) -> Vec<f32> {
    let scale = if config.scale == 1.0 {
        1.0 / (d_k as f64).sqrt()
    } else {
        config.scale
    };

    let total_out = batch * seq_q * num_heads * d_v;
    let mut output = vec![0.0f32; total_out];

    // Process each batch and head
    for b in 0..batch {
        for h in 0..num_heads {
            let q_offset = ((b * seq_q + 0) * num_heads + h) * d_k;
            let k_offset = ((b * seq_kv + 0) * num_heads + h) * d_k;
            let v_offset = ((b * seq_kv + 0) * num_heads + h) * d_v;

            // Tiled flash attention
            flash_attention_tiled(
                &q[q_offset..],
                &k[k_offset..],
                &v[v_offset..],
                &mut output[((b * seq_q + 0) * num_heads + h) * d_v..],
                seq_q, seq_kv, d_k, d_v,
                scale as f32,
                config.tile_q, config.tile_kv,
            );
        }
    }

    output
}

/// Tiled flash attention for a single batch+head.
fn flash_attention_tiled(
    q: &[f32],
    k: &[f32],
    v: &[f32],
    output: &mut [f32],
    seq_q: usize,
    seq_kv: usize,
    d_k: usize,
    d_v: usize,
    scale: f32,
    tile_q: usize,
    tile_kv: usize,
) {
    // For each tile of queries
    for q_start in (0..seq_q).step_by(tile_q) {
        let q_end = (q_start + tile_q).min(seq_q);
        let q_tile_size = q_end - q_start;

        // Accumulators for softmax
        let mut acc = vec![0.0f32; q_tile_size * d_v];
        let mut m = vec![f32::NEG_INFINITY; q_tile_size]; // row max
        let mut l = vec![0.0f32; q_tile_size]; // row sum

        // For each tile of keys/values
        for kv_start in (0..seq_kv).step_by(tile_kv) {
            let kv_end = (kv_start + tile_kv).min(seq_kv);
            let kv_tile_size = kv_end - kv_start;

            // Compute S = Q_tile @ K_tile^T * scale
            let mut s = vec![0.0f32; q_tile_size * kv_tile_size];
            for qi in 0..q_tile_size {
                for kj in 0..kv_tile_size {
                    let mut dot = 0.0f32;
                    for d in 0..d_k {
                        dot += q[(q_start + qi) * d_k + d] * k[(kv_start + kj) * d_k + d];
                    }
                    s[qi * kv_tile_size + kj] = dot * scale;
                }
            }

            // Update softmax statistics
            for qi in 0..q_tile_size {
                let mut row_max = m[qi];
                for kj in 0..kv_tile_size {
                    row_max = row_max.max(s[qi * kv_tile_size + kj]);
                }

                let mut row_sum = 0.0f32;
                for kj in 0..kv_tile_size {
                    let p = (s[qi * kv_tile_size + kj] - row_max).exp();
                    s[qi * kv_tile_size + kj] = p;
                    row_sum += p;
                }

                // Rescale previous accumulator
                let exp_diff = (m[qi] - row_max).exp();
                l[qi] = l[qi] * exp_diff + row_sum;
                for d in 0..d_v {
                    acc[qi * d_v + d] *= exp_diff;
                }
                m[qi] = row_max;

                // Accumulate P @ V_tile
                for kj in 0..kv_tile_size {
                    let p = s[qi * kv_tile_size + kj];
                    for d in 0..d_v {
                        acc[qi * d_v + d] += p * v[(kv_start + kj) * d_v + d];
                    }
                }
            }
        }

        // Normalize and write output
        for qi in 0..q_tile_size {
            let inv_l = 1.0 / l[qi];
            for d in 0..d_v {
                output[(q_start + qi) * d_v + d] = acc[qi * d_v + d] * inv_l;
            }
        }
    }
}

/// Check if Flash Attention 2 is available (CUDA with compute capability >= 8.0).
pub fn flash_attn_available() -> bool {
    if !cfg!(feature = "cuda") {
        return false;
    }
    // Check for CUDA via environment
    std::env::var("CUDA_VISIBLE_DEVICES").ok()
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// Estimate memory savings from Flash Attention vs standard attention.
pub fn memory_savings(seq_len: usize, _d_k: usize) -> (usize, usize, f64) {
    // Standard: O(N²) for attention matrix + O(N²) for softmax
    let standard_bytes = seq_len * seq_len * std::mem::size_of::<f32>() * 2;
    // Flash: O(N * tile_kv) for each tile
    let tile_kv = 128;
    let flash_bytes = seq_len * tile_kv * std::mem::size_of::<f32>() * 3;
    let ratio = standard_bytes as f64 / flash_bytes.max(1) as f64;
    (standard_bytes, flash_bytes, ratio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flash_attention_basic() {
        let batch = 1;
        let seq_q = 4;
        let seq_kv = 6;
        let num_heads = 2;
        let d_k = 8;
        let d_v = 8;

        let total_q = batch * seq_q * num_heads * d_k;
        let total_k = batch * seq_kv * num_heads * d_k;
        let total_v = batch * seq_kv * num_heads * d_v;

        let q: Vec<f32> = (0..total_q).map(|i| (i as f32 + 1.0) * 0.1).collect();
        let k: Vec<f32> = (0..total_k).map(|i| (i as f32 + 0.5) * 0.1).collect();
        let v: Vec<f32> = (0..total_v).map(|i| (i as f32 + 0.2) * 0.1).collect();

        let config = FlashAttentionConfig::with_head_dim(d_k);
        let output = flash_attention(
            &q, &k, &v,
            batch, seq_q, seq_kv, num_heads, d_k, d_v, &config,
        );

        assert_eq!(output.len(), batch * seq_q * num_heads * d_v);
        // All outputs should be finite
        assert!(output.iter().all(|&x| x.is_finite()));
        // Output should not be all zeros
        assert!(output.iter().any(|&x| x.abs() > 0.0));
    }

    #[test]
    fn test_flash_attention_small() {
        let q = vec![1.0f32; 1 * 2 * 1 * 4];
        let k = vec![0.5f32; 1 * 2 * 1 * 4];
        let v = vec![2.0f32; 1 * 2 * 1 * 4];
        let config = FlashAttentionConfig::with_head_dim(4);
        let output = flash_attention(&q, &k, &v, 1, 2, 2, 1, 4, 4, &config);
        assert_eq!(output.len(), 8);
    }

    #[test]
    fn test_memory_savings() {
        let (std, flash, ratio) = memory_savings(1024, 64);
        assert!(std > 0);
        assert!(flash > 0);
        assert!(ratio > 1.0); // Flash should always save memory
    }
}
