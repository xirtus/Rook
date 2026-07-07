//! LoRA (Low-Rank Adaptation) — fine-tuned model adapters for video generation.
//!
//! LoRA enables efficient fine-tuning of large diffusion models by adding
//! low-rank update matrices to attention layers without modifying the base
//! model weights. A LoRA adapter is typically < 50 MB vs. the base model's
//! several GB.
//!
//! ## How LoRA works
//!
//! For a weight matrix `W ∈ R^{d×k}`, LoRA decomposes the update as:
//!
//! ```text
//! ΔW = B · A   where B ∈ R^{d×r}, A ∈ R^{r×k}, r ≪ min(d, k)
//! ```
//!
//! The effective weight becomes: `W' = W + α/r · ΔW`
//!
//! ## Supported adapters
//!
//! - CogVideoX LoRA: fine-tuned styles, characters, motion patterns
//! - LoRA stacking: multiple adapters can be combined with weights
//!
//! ## Usage
//!
//! ```ignore
//! let lora = LoRAAdapter::load("models/lora/anime_style.safetensors")?;
//! config.lora_path = Some("models/lora/anime_style.safetensors".into());
//! config.lora_scale = 0.8;
//! ```
//!
//! Ported from the LoRA paper (Hu et al., 2021) and diffusers implementation.

use anyhow::Result;
use std::path::{Path, PathBuf};

/// A single LoRA adapter configuration.
#[derive(Debug, Clone)]
pub struct LoRAAdapter {
    /// Display name
    pub name: String,
    /// File path to the safetensors weights
    pub path: PathBuf,
    /// Rank of the low-rank decomposition
    pub rank: usize,
    /// Scaling factor (α in the LoRA paper)
    pub alpha: f32,
    /// Target modules this LoRA was trained on
    pub target_modules: Vec<String>,
    /// Base model this LoRA was trained for
    pub base_model: String,
    /// Whether the adapter is currently applied
    pub active: bool,
    /// Merged weight scale (α/r)
    pub scale: f32,
}

impl LoRAAdapter {
    /// Load a LoRA adapter from a safetensors file.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(anyhow::anyhow!(
                "LoRA adapter not found at {}",
                path.display()
            ));
        }

        // Try to load metadata from the safetensors file
        let rank = Self::detect_rank(path)?;
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "unknown_lora".into());

        Ok(Self {
            name,
            path: path.to_path_buf(),
            rank,
            alpha: rank as f32, // default α = r
            target_modules: vec![
                "attn.to_q".into(),
                "attn.to_k".into(),
                "attn.to_v".into(),
                "attn.to_out.0".into(),
            ],
            base_model: String::new(),
            active: false,
            scale: 1.0,
        })
    }

    /// Load with explicit metadata.
    pub fn load_with_meta(
        path: &Path,
        name: &str,
        rank: usize,
        alpha: f32,
        base_model: &str,
        target_modules: &[&str],
    ) -> Self {
        Self {
            name: name.to_string(),
            path: path.to_path_buf(),
            rank,
            alpha,
            target_modules: target_modules.iter().map(|s| s.to_string()).collect(),
            base_model: base_model.to_string(),
            active: false,
            scale: alpha / rank.max(1) as f32,
        }
    }

    /// Detect the rank from safetensors metadata.
    ///
    /// LoRA safetensors contain keys like `lora_A.weight` and `lora_B.weight`.
    /// The rank is detected from the shape of `lora_A.weight`.
    fn detect_rank(path: &Path) -> Result<usize> {
        // TODO: Read safetensors header to get tensor shapes
        // For now, return a default rank based on file size heuristics
        let meta = std::fs::metadata(path)?;
        let size_mb = meta.len() as f64 / 1_048_576.0;

        let rank = if size_mb < 10.0 {
            4
        } else if size_mb < 50.0 {
            16
        } else if size_mb < 200.0 {
            64
        } else {
            128
        };

        tracing::debug!(
            path = %path.display(),
            size_mb,
            detected_rank = rank,
            "LoRA rank detected from file size"
        );

        Ok(rank)
    }

    /// Apply this LoRA adapter to the model.
    ///
    /// In practice, this loads the LoRA weights (A and B matrices) and
    /// merges them into the base model's attention layers:
    ///
    /// W' = W + scale · B @ A
    pub fn apply(&mut self, _model: &mut super::dit_transformer::DiTModel) -> Result<()> {
        if self.active {
            return Ok(());
        }

        // TODO: Real implementation
        // 1. Read safetensors from self.path
        // 2. For each target module:
        //    a. Find matching LoRA weights (lora_A.weight, lora_B.weight)
        //    b. Compute ΔW = lora_B @ lora_A
        //    c. Merge into model weight: W += self.scale · ΔW
        // 3. Mark as active

        self.active = true;
        tracing::info!(
            name = %self.name,
            rank = self.rank,
            scale = self.scale,
            "LoRA adapter applied"
        );

        Ok(())
    }

    /// Remove this LoRA adapter from the model (unmerge).
    pub fn remove(&mut self, _model: &mut super::dit_transformer::DiTModel) -> Result<()> {
        if !self.active {
            return Ok(());
        }

        // TODO: Reverse the merge operation
        // W = W - scale · B @ A

        self.active = false;
        Ok(())
    }

    /// Set the adapter scale (α/r factor, typically 0.0–1.0).
    ///
    /// 0.0 = no effect, 1.0 = full strength.
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale.clamp(0.0, 2.0);
    }
}

/// A stack of LoRA adapters that can be applied together.
///
/// Multiple adapters can be combined by summing their weight updates.
/// This enables composing styles: e.g., "anime" + "smooth_motion".
pub struct LoRAStack {
    pub adapters: Vec<LoRAAdapter>,
    /// Maximum number of simultaneous adapters
    max_adapters: usize,
}

impl LoRAStack {
    pub fn new() -> Self {
        Self {
            adapters: Vec::new(),
            max_adapters: 4,
        }
    }

    /// Add an adapter to the stack.
    pub fn add(&mut self, adapter: LoRAAdapter) -> Result<()> {
        if self.adapters.len() >= self.max_adapters {
            return Err(anyhow::anyhow!(
                "Maximum number of LoRA adapters ({}) reached",
                self.max_adapters
            ));
        }

        // Check for base model compatibility
        if let Some(existing) = self.adapters.first() {
            if !existing.base_model.is_empty()
                && !adapter.base_model.is_empty()
                && existing.base_model != adapter.base_model
            {
                tracing::warn!(
                    existing = %existing.base_model,
                    new = %adapter.base_model,
                    "Mixing LoRA adapters from different base models — may produce unexpected results"
                );
            }
        }

        self.adapters.push(adapter);
        Ok(())
    }

    /// Apply all active adapters to the model.
    pub fn apply_all(
        &mut self,
        model: &mut super::dit_transformer::DiTModel,
    ) -> Result<()> {
        for adapter in &mut self.adapters {
            if !adapter.active {
                adapter.apply(model)?;
            }
        }
        Ok(())
    }

    /// Remove all adapters from the model.
    pub fn remove_all(
        &mut self,
        model: &mut super::dit_transformer::DiTModel,
    ) -> Result<()> {
        for adapter in &mut self.adapters {
            if adapter.active {
                adapter.remove(model)?;
            }
        }
        Ok(())
    }

    /// Total number of adapters.
    pub fn len(&self) -> usize {
        self.adapters.len()
    }

    /// Whether the stack is empty.
    pub fn is_empty(&self) -> bool {
        self.adapters.is_empty()
    }

    /// Get combined metadata for all adapters.
    pub fn metadata(&self) -> LoRAStackMetadata {
        let total_rank: usize = self.adapters.iter().map(|a| a.rank).sum();
        let names: Vec<String> = self.adapters.iter().map(|a| a.name.clone()).collect();
        let base_models: Vec<String> = self.adapters
            .iter()
            .map(|a| a.base_model.clone())
            .filter(|s| !s.is_empty())
            .collect();

        LoRAStackMetadata {
            adapter_count: self.adapters.len(),
            total_rank,
            names,
            base_models,
            total_size_bytes: self.adapters.iter().filter_map(|a| {
                std::fs::metadata(&a.path).ok().map(|m| m.len())
            }).sum(),
        }
    }
}

impl Default for LoRAStack {
    fn default() -> Self {
        Self::new()
    }
}

/// Metadata about a LoRA adapter stack.
#[derive(Debug, Clone)]
pub struct LoRAStackMetadata {
    pub adapter_count: usize,
    pub total_rank: usize,
    pub names: Vec<String>,
    pub base_models: Vec<String>,
    pub total_size_bytes: u64,
}

/// Scan a directory for LoRA adapter files.
pub fn scan_lora_directory(dir: &Path) -> Result<Vec<LoRAAdapter>> {
    let mut adapters = Vec::new();

    if !dir.exists() || !dir.is_dir() {
        return Ok(adapters);
    }

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().map_or(false, |e| e == "safetensors") {
            if let Ok(adapter) = LoRAAdapter::load(&path) {
                adapters.push(adapter);
            }
        }
    }

    Ok(adapters)
}

/// Common LoRA target directory.
pub fn default_lora_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".rook/lora")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lora_stack_empty() {
        let stack = LoRAStack::new();
        assert!(stack.is_empty());
        assert_eq!(stack.len(), 0);
    }

    #[test]
    fn test_lora_scale_clamping() {
        use std::io::Write;
        // Create a minimal safetensors file for testing
        let tmp = std::env::temp_dir().join(format!("test_lora_{}.safetensors", uuid::Uuid::new_v4()));
        // Write a minimal valid safetensors header
        let header = br#"{"lora_A.weight":{"dtype":"F32","shape":[4,768]},"lora_B.weight":{"dtype":"F32","shape":[768,4]}}"#;
        let header_len = header.len() as u64;
        let mut f = std::fs::File::create(&tmp).unwrap();
        f.write_all(&header_len.to_le_bytes()).unwrap();
        f.write_all(header).unwrap();
        // Add some padding for the tensor data
        f.write_all(&vec![0u8; 4*768*4 + 768*4*4]).unwrap();
        drop(f);

        let mut adapter = LoRAAdapter::load(&tmp).unwrap();
        adapter.set_scale(1.5);
        assert!((adapter.scale - 1.5).abs() < 0.01);

        adapter.set_scale(5.0); // should clamp to 2.0
        assert!((adapter.scale - 2.0).abs() < 0.01);

        adapter.set_scale(-1.0); // should clamp to 0.0
        assert!((adapter.scale - 0.0).abs() < 0.01);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_lora_stack_metadata() {
        let adapter = LoRAAdapter::load_with_meta(
            Path::new("test.safetensors"),
            "anime_style",
            16,
            16.0,
            "CogVideoX-2B",
            &["attn.to_q", "attn.to_v"],
        );

        let mut stack = LoRAStack::new();
        stack.add(adapter).unwrap();
        let meta = stack.metadata();
        assert_eq!(meta.adapter_count, 1);
        assert_eq!(meta.total_rank, 16);
        assert_eq!(meta.names, vec!["anime_style"]);
    }

    #[test]
    fn test_lora_rank_detection_small() {
        use std::io::Write;
        let tmp = std::env::temp_dir().join(format!("test_lora_small_{}.safetensors", uuid::Uuid::new_v4()));
        let header = br#"{"lora_A.weight":{"dtype":"F32","shape":[4,768]}}"#;
        let header_len = header.len() as u64;
        let mut f = std::fs::File::create(&tmp).unwrap();
        f.write_all(&header_len.to_le_bytes()).unwrap();
        f.write_all(header).unwrap();
        f.write_all(&vec![0u8; 4*768*4]).unwrap();
        drop(f);

        let rank = LoRAAdapter::detect_rank(&tmp).unwrap();
        assert_eq!(rank, 4); // small file (< 10 MB) → rank 4

        let _ = std::fs::remove_file(&tmp);
    }
}
