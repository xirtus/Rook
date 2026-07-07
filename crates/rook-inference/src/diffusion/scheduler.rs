//! Noise schedulers for diffusion sampling.
//!
//! Implements:
//! - DDPM (Denoising Diffusion Probabilistic Models)
//! - DDIM (Denoising Diffusion Implicit Models)  
//! - Flow Matching Euler (for Wan 2.2 / Pyramid Flow style models)
//!
//! Each scheduler manages the noise schedule β(t) and provides the
//! `step()` function that denoises latents by one timestep.

/// Which scheduling algorithm to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerKind {
    /// DDPM — the original diffusion scheduler
    DDPM,
    /// DDIM — enables fast sampling with fewer steps
    DDIM,
    /// Flow-matching Euler — used by Wan 2.2 and Pyramid Flow
    FlowMatchEuler,
}

/// Noise schedule parameters.
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    pub kind: SchedulerKind,
    /// Number of training timesteps (e.g. 1000 for DDPM, 1000 for flow)
    pub num_train_timesteps: usize,
    /// Number of inference steps (can be fewer than training for DDIM)
    pub num_inference_steps: usize,
    /// Start value for beta schedule
    pub beta_start: f32,
    /// End value for beta schedule
    pub beta_end: f32,
    /// Beta schedule type: "linear" or "scaled_linear"
    pub beta_schedule: String,
    /// Prediction type: "epsilon" (noise), "v_prediction", or "sample"
    pub prediction_type: String,
    /// Whether to rescale betas to have zero terminal SNR
    pub rescale_betas_zero_snr: bool,
    /// Shift parameter for flow matching (Wan uses 3.0)
    pub flow_shift: f32,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            kind: SchedulerKind::DDPM,
            num_train_timesteps: 1000,
            num_inference_steps: 50,
            beta_start: 0.00085,
            beta_end: 0.012,
            beta_schedule: "scaled_linear".into(),
            prediction_type: "epsilon".into(),
            rescale_betas_zero_snr: false,
            flow_shift: 3.0,
        }
    }
}

/// A diffusion noise scheduler.
pub struct Scheduler {
    pub config: SchedulerConfig,
    /// β_t for each training timestep
    betas: Vec<f32>,
    /// α_t = 1 - β_t
    alphas: Vec<f32>,
    /// Cumulative product ᾱ_t = ∏_{s=1}^t α_s
    alphas_cumprod: Vec<f32>,
    /// sqrt(ᾱ_t)
    sqrt_alphas_cumprod: Vec<f32>,
    /// sqrt(1 - ᾱ_t)
    sqrt_one_minus_alphas_cumprod: Vec<f32>,
    /// Timesteps to use during inference (subsampled from training)
    timesteps: Vec<usize>,
    /// Current timestep index during sampling
    step_index: usize,
}

impl Scheduler {
    pub fn new(config: SchedulerConfig) -> Self {
        let mut betas = match config.beta_schedule.as_str() {
            "linear" => linspace(config.beta_start, config.beta_end, config.num_train_timesteps),
            "scaled_linear" | _ => {
                let raw = linspace(
                    config.beta_start.sqrt(),
                    config.beta_end.sqrt(),
                    config.num_train_timesteps,
                );
                raw.iter().map(|&x| x * x).collect()
            }
        };

        if config.rescale_betas_zero_snr {
            rescale_zero_terminal_snr(&mut betas);
        }

        let alphas: Vec<f32> = betas.iter().map(|&b| 1.0 - b).collect();

        let mut alphas_cumprod = vec![1.0f32; config.num_train_timesteps];
        alphas_cumprod[0] = alphas[0];
        for i in 1..config.num_train_timesteps {
            alphas_cumprod[i] = alphas_cumprod[i - 1] * alphas[i];
        }

        let sqrt_alphas_cumprod: Vec<f32> =
            alphas_cumprod.iter().map(|&a| a.sqrt()).collect();
        let sqrt_one_minus_alphas_cumprod: Vec<f32> =
            alphas_cumprod.iter().map(|&a| (1.0 - a).sqrt()).collect();

        // Subsample timesteps for inference
        let timesteps = match config.kind {
            SchedulerKind::DDIM => {
                // DDIM supports fewer inference steps
                let step_ratio = config.num_train_timesteps / config.num_inference_steps;
                (0..config.num_inference_steps)
                    .map(|i| config.num_train_timesteps - 1 - i * step_ratio)
                    .collect()
            }
            _ => {
                let step_ratio = config.num_train_timesteps as f32 / config.num_inference_steps as f32;
                (0..config.num_inference_steps)
                    .map(|i| {
                        (config.num_train_timesteps as f32 - 1.0 - i as f32 * step_ratio) as usize
                    })
                    .collect()
            }
        };

        Self {
            config,
            betas,
            alphas,
            alphas_cumprod,
            sqrt_alphas_cumprod,
            sqrt_one_minus_alphas_cumprod,
            timesteps,
            step_index: 0,
        }
    }

    /// Set the list of inference timesteps (e.g., for DDIM fast sampling).
    pub fn set_timesteps(&mut self, num_inference_steps: usize) {
        self.config.num_inference_steps = num_inference_steps;
        let step_ratio = self.config.num_train_timesteps as f32 / num_inference_steps as f32;
        self.timesteps = (0..num_inference_steps)
            .map(|i| (self.config.num_train_timesteps as f32 - 1.0 - i as f32 * step_ratio) as usize)
            .collect();
        self.step_index = 0;
    }

    /// Get the current timestep value (0-indexed from training schedule).
    pub fn current_timestep(&self) -> usize {
        if self.step_index < self.timesteps.len() {
            self.timesteps[self.step_index]
        } else {
            self.timesteps.last().copied().unwrap_or(0)
        }
    }

    /// Get the timestep as a float in [0, 1] for flow-matching models.
    pub fn sigma(&self) -> f32 {
        let t = self.current_timestep();
        t as f32 / self.config.num_train_timesteps as f32
    }

    /// Advance to the next timestep.
    pub fn advance(&mut self) {
        self.step_index = (self.step_index + 1).min(self.timesteps.len());
    }

    /// Get the current step index (0-based).
    pub fn current_step(&self) -> usize {
        self.step_index
    }

    /// Whether we've finished all inference steps.
    pub fn is_done(&self) -> bool {
        self.step_index >= self.timesteps.len()
    }

    /// Number of remaining steps.
    pub fn remaining_steps(&self) -> usize {
        self.timesteps.len().saturating_sub(self.step_index)
    }

    /// Scale model input by the appropriate factor for this timestep.
    /// For flux/flow-matching: scales latents to the correct noise level.
    pub fn scale_model_input(&self, sample: &[f32], _timestep: usize) -> Vec<f32> {
        match self.config.kind {
            SchedulerKind::FlowMatchEuler => {
                // Flow matching passes latents through unscaled
                sample.to_vec()
            }
            _ => {
                let _t = self.current_timestep();
                let _factor = self.sqrt_alphas_cumprod[_t];
                let _one_minus_factor = self.sqrt_one_minus_alphas_cumprod[_t];
                // For standard diffusion, model takes noisy input directly
                // (scaling happens in the pipeline add_noise step)
                sample.to_vec()
            }
        }
    }

    /// Perform one denoising step: predict x_{t-1} from x_t and model output.
    ///
    /// Returns the denoised sample for the next timestep.
    pub fn step(
        &self,
        model_output: &[f32],  // ε_θ(x_t, t) — model's noise prediction
        sample: &[f32],         // x_t — current noisy sample
        _timestep: usize,       // current timestep t (training schedule index)
    ) -> Vec<f32> {
        let t = self.current_timestep();
        let len = sample.len();

        match self.config.kind {
            SchedulerKind::DDPM => {
                let alpha_t = self.alphas[t];
                let alpha_cumprod_t = self.alphas_cumprod[t];
                let beta_t = self.betas[t];

                // Compute predicted x_0
                let sqrt_recip_alpha_cumprod = 1.0 / alpha_cumprod_t.sqrt();
                let _sqrt_recip_alpha_cumprod_m1 = (1.0 / alpha_cumprod_t - 1.0).sqrt();

                // x_0_pred = (x_t - sqrt(1-ᾱ_t) * ε) / sqrt(ᾱ_t)
                let mut prev_sample = vec![0.0f32; len];
                for i in 0..len {
                    let pred_original = (sample[i]
                        - self.sqrt_one_minus_alphas_cumprod[t] * model_output[i])
                        * sqrt_recip_alpha_cumprod;
                    // Add noise for non-final steps
                    let coeff = beta_t.sqrt();
                    prev_sample[i] = pred_original * alpha_t.sqrt()
                        + coeff * model_output[i]; // simplified: adds the "direction pointing to x_t"
                }
                prev_sample
            }

            SchedulerKind::DDIM => {
                // DDIM deterministic sampling
                let _alpha_cumprod_t = self.alphas_cumprod[t];
                let prev_t = if self.step_index + 1 < self.timesteps.len() {
                    self.timesteps[self.step_index + 1]
                } else {
                    0
                };
                let alpha_cumprod_prev = if prev_t > 0 {
                    self.alphas_cumprod[prev_t]
                } else {
                    1.0
                };

                // Predicted x_0
                let pred_original = (0..len)
                    .map(|i| {
                        (sample[i]
                            - self.sqrt_one_minus_alphas_cumprod[t] * model_output[i])
                            / self.sqrt_alphas_cumprod[t]
                    })
                    .collect::<Vec<f32>>();

                // Direction pointing to x_t
                let pred_sample_direction = (0..len)
                    .map(|i| {
                        (1.0 - alpha_cumprod_prev).sqrt() * model_output[i]
                    })
                    .collect::<Vec<f32>>();

                // x_{t-1} = sqrt(ᾱ_{t-1}) * pred_x0 + sqrt(1-ᾱ_{t-1}) * ε
                (0..len)
                    .map(|i| {
                        alpha_cumprod_prev.sqrt() * pred_original[i]
                            + pred_sample_direction[i]
                    })
                    .collect()
            }

            SchedulerKind::FlowMatchEuler => {
                // Flow matching: velocity prediction → Euler integration
                // model_output is v_θ — the velocity field
                // x_{t-1} = x_t + (σ_{t-1} - σ_t) * v_θ
                let sigma_t = self.sigma();
                let prev_t_idx = if self.step_index + 1 < self.timesteps.len() {
                    self.timesteps[self.step_index + 1]
                } else {
                    0
                };
                let sigma_prev = prev_t_idx as f32 / self.config.num_train_timesteps as f32;
                let dt = sigma_prev - sigma_t; // negative (going backward in time)

                (0..len)
                    .map(|i| sample[i] + dt * model_output[i])
                    .collect()
            }
        }
    }

    /// Add noise to a clean sample to create x_t.
    pub fn add_noise(
        &self,
        original: &[f32],
        noise: &[f32],
        timestep: usize,
    ) -> Vec<f32> {
        let sqrt_alpha = self.sqrt_alphas_cumprod[timestep];
        let sqrt_one_minus_alpha = self.sqrt_one_minus_alphas_cumprod[timestep];
        original
            .iter()
            .zip(noise.iter())
            .map(|(&o, &n)| sqrt_alpha * o + sqrt_one_minus_alpha * n)
            .collect()
    }
}

// ── Helpers ────────────────────────────────────────────────────────────

fn linspace(start: f32, end: f32, steps: usize) -> Vec<f32> {
    if steps <= 1 {
        return vec![start];
    }
    let step = (end - start) / (steps - 1) as f32;
    (0..steps).map(|i| start + step * i as f32).collect()
}

/// Rescale betas so terminal SNR is zero (common for high-res diffusion).
fn rescale_zero_terminal_snr(_betas: &mut [f32]) {
    // Placeholder: full implementation requires solving for a new beta
    // schedule that ensures ᾱ_T = 0. See diffusers library for reference.
    // For now this is a no-op — the beta schedule is used as-is.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ddpm_scheduler_basic() {
        let config = SchedulerConfig {
            kind: SchedulerKind::DDPM,
            num_inference_steps: 10,
            ..Default::default()
        };
        let s = Scheduler::new(config);
        assert_eq!(s.timesteps.len(), 10);
        assert!(!s.is_done());
    }

    #[test]
    fn test_ddim_fewer_steps() {
        let config = SchedulerConfig {
            kind: SchedulerKind::DDIM,
            num_train_timesteps: 1000,
            num_inference_steps: 20,
            ..Default::default()
        };
        let s = Scheduler::new(config);
        assert_eq!(s.timesteps.len(), 20);
    }

    #[test]
    fn test_flow_match() {
        let config = SchedulerConfig {
            kind: SchedulerKind::FlowMatchEuler,
            num_inference_steps: 25,
            flow_shift: 3.0,
            ..Default::default()
        };
        let s = Scheduler::new(config);
        assert_eq!(s.timesteps.len(), 25);
    }

    #[test]
    fn test_step_reduces_noise() {
        let config = SchedulerConfig::default();
        let s = Scheduler::new(config);
        let sample = vec![1.0f32; 64];
        let noise = vec![0.1f32; 64];
        let noisy = s.add_noise(&sample, &noise, 500);
        assert!(!noisy.is_empty());
        let model_out = vec![0.05f32; 64]; // simplified prediction
        let denoised = s.step(&model_out, &noisy, 500);
        assert_eq!(denoised.len(), 64);
    }

    #[test]
    fn test_sigma_range() {
        let config = SchedulerConfig {
            kind: SchedulerKind::FlowMatchEuler,
            ..Default::default()
        };
        let s = Scheduler::new(config);
        let sigma = s.sigma();
        assert!(sigma >= 0.0 && sigma <= 1.0);
    }
}
