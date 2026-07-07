//! Diffusion model infrastructure for Rook.
//!
//! Provides the building blocks used by video diffusion models:
//! - **scheduler** — Noise schedulers (DDPM, DDIM, FlowMatchEuler)
//! - **vae** — Variational Autoencoder (decode latent → pixels)
//! - **pipeline** — Diffusion sampling loop with CFG guidance

pub mod scheduler;
pub mod vae;
pub mod pipeline;

pub use scheduler::Scheduler;
pub use vae::VideoVae;
pub use pipeline::{DiffusionConfig, DiffusionPipeline, GenerationResult};
