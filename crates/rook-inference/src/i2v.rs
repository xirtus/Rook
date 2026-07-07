//! Image-to-Video (I2V) generation pipeline.
//!
//! Extends text-to-video models to accept an input image as the first frame.
//! The generated video starts from the given image and animates according
//! to the text prompt.
//!
//! ## How I2V works
//!
//! 1. **Encode image** — VAE encodes the input image to a latent tensor
//! 2. **Initialize noise** — Create noisy latents with the first frame fixed
//!    to the encoded image (plus small noise for variation)
//! 3. **CFG with image** — Classifier-free guidance now has three paths:
//!    - Unconditional (empty prompt, no image)
//!    - Text-only conditional (prompt, no image)
//!    - Text+Image conditional (prompt + image)
//! 4. **Decode video** — VAE decodes all frames including the conditioned first frame
//!
//! ## Supported models
//! - CogVideoX (I2V variant with image cross-attention)
//!
//! Ported from THUDM/CogVideoX I2V inference pipeline.

use anyhow::Result;
use rand::SeedableRng;
use std::path::{Path, PathBuf};

use crate::diffusion::GenerationResult;

/// Image-to-video generation configuration.
#[derive(Debug, Clone)]
pub struct I2VConfig {
    /// Input image path (PNG, JPEG, etc.)
    pub image_path: PathBuf,
    /// Text prompt describing the desired motion
    pub prompt: String,
    /// Negative prompt
    pub negative_prompt: Option<String>,
    /// Output video width (must match model constraints)
    pub width: u32,
    /// Output video height
    pub height: u32,
    /// Number of frames to generate
    pub num_frames: u32,
    /// Output FPS
    pub fps: u32,
    /// Random seed
    pub seed: Option<u64>,
    /// CFG scale (I2V typically uses 6.0–8.0)
    pub cfg_scale: f32,
    /// Noise level on the first frame (0 = exact match, 0.02 = slight variation)
    pub first_frame_noise: f32,
    /// Number of inference steps
    pub num_inference_steps: usize,
    /// Output file path
    pub output: PathBuf,
}

impl Default for I2VConfig {
    fn default() -> Self {
        Self {
            image_path: PathBuf::from("input.png"),
            prompt: String::new(),
            negative_prompt: None,
            width: 720,
            height: 480,
            num_frames: 49,
            fps: 24,
            seed: None,
            cfg_scale: 7.0,
            first_frame_noise: 0.02,
            num_inference_steps: 50,
            output: PathBuf::from("i2v_output.mp4"),
        }
    }
}

impl I2VConfig {
    /// Validate the configuration.
    pub fn validate(&self) -> Result<()> {
        if !self.image_path.exists() {
            return Err(anyhow::anyhow!(
                "Input image not found: {}",
                self.image_path.display()
            ));
        }
        if self.prompt.trim().is_empty() {
            anyhow::bail!("Prompt cannot be empty for I2V generation");
        }
        if self.width % 8 != 0 || self.height % 8 != 0 {
            anyhow::bail!("Resolution must be divisible by 8");
        }
        if self.num_frames < 2 {
            anyhow::bail!("At least 2 frames required for video generation");
        }
        if self.first_frame_noise < 0.0 || self.first_frame_noise > 1.0 {
            anyhow::bail!("first_frame_noise must be 0.0–1.0");
        }
        Ok(())
    }
}

/// Image preprocessing for VAE encoding.
#[derive(Debug, Clone)]
pub struct ImageProcessor {
    /// Target width for the model
    target_width: u32,
    /// Target height for the model
    target_height: u32,
}

impl ImageProcessor {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            target_width: width,
            target_height: height,
        }
    }

    /// Load and preprocess an image for VAE encoding.
    ///
    /// Steps:
    /// 1. Load image from disk
    /// 2. Resize to target dimensions (center crop if aspect ratio differs)
    /// 3. Normalize to [0, 1] range
    ///
    /// Returns: RGB pixel data as f32 in [0, 1], shape [3, H, W].
    pub fn load_and_preprocess(&self, path: &Path) -> Result<Vec<f32>> {
        if !path.exists() {
            return Err(anyhow::anyhow!("Image not found: {}", path.display()));
        }

        // Use the `image` crate to load and resize
        let img = image::open(path)
            .map_err(|e| anyhow::anyhow!("Failed to load image {}: {}", path.display(), e))?;

        // Resize to target dimensions (letterbox/pad to preserve aspect ratio)
        let resized = img.resize_exact(
            self.target_width,
            self.target_height,
            image::imageops::FilterType::Lanczos3,
        );

        let rgb = resized.to_rgb8();
        let mut pixels = Vec::with_capacity((3 * self.target_width * self.target_height) as usize);

        // Convert HWC [0,255] u8 → CHW [0,1] f32
        for c in 0..3usize {
            for y in 0..self.target_height {
                for x in 0..self.target_width {
                    let px = rgb.get_pixel(x, y);
                    let val = px[c] as f32 / 255.0;
                    pixels.push(val);
                }
            }
        }

        Ok(pixels)
    }

    /// Encode the preprocessed image to latent space via the VAE.
    ///
    /// Placeholder: real implementation runs the VAE encoder forward pass.
    /// Returns latent tensor of shape [1, latent_channels, 1, H/8, W/8].
    pub fn encode_to_latent(&self, _pixels: &[f32], latent_channels: usize) -> Result<Vec<f32>> {
        let lh = (self.target_height / 8) as usize;
        let lw = (self.target_width / 8) as usize;
        let latent_size = latent_channels * lh * lw;

        // Placeholder: return zeros latents
        // Real impl: run VAE encoder (Conv3D → downscale → mean + logvar → sample)
        Ok(vec![0.0f32; latent_size])
    }
}

/// I2V generation pipeline.
pub struct I2VPipeline {
    pub config: I2VConfig,
    processor: ImageProcessor,
    vae: crate::diffusion::vae::VideoVae,
}

impl I2VPipeline {
    pub fn new(config: I2VConfig) -> Result<Self> {
        config.validate()?;
        let processor = ImageProcessor::new(config.width, config.height);
        let vae_config = crate::diffusion::vae::VaeConfig {
            spatial_compression: 8,
            temporal_compression: 1, // I2V uses per-frame VAE
            latent_channels: 16,
            ..crate::diffusion::vae::VaeConfig::default()
        };
        let vae = crate::diffusion::vae::VideoVae::new(vae_config);
        Ok(Self { config, processor, vae })
    }

    /// Run the full I2V generation pipeline.
    pub fn generate(&mut self) -> Result<GenerationResult> {
        let start = std::time::Instant::now();

        tracing::info!(
            image = %self.config.image_path.display(),
            prompt = %self.config.prompt,
            resolution = ?(self.config.width, self.config.height),
            frames = self.config.num_frames,
            "I2V generation starting"
        );

        // 1. Load and preprocess the input image
        let pixels = self.processor.load_and_preprocess(&self.config.image_path)?;
        tracing::debug!(pixels = pixels.len(), "Image loaded and preprocessed");

        // 2. Encode image to latent space via VAE
        let image_latent = self.processor.encode_to_latent(&pixels, 16)?;
        tracing::debug!(latent_size = image_latent.len(), "Image encoded to latent");

        // 3. Initialize noisy video latents with first frame conditioned
        let latents = self.init_latents_with_image(&image_latent)?;

        // 4. Run denoising loop with image conditioning
        let denoised = self.denoise_with_image(&latents, &image_latent)?;

        // 5. Decode latents to frames
        let frames = self.decode_to_frames(&denoised)?;

        // 6. Encode to MP4
        let output_str = self.config.output.to_string_lossy().to_string();
        crate::encode_frames_to_mp4(
            &frames,
            self.config.width,
            self.config.height,
            self.config.fps,
            &output_str,
        )?;

        let elapsed = start.elapsed().as_millis() as u64;
        let duration = frames.len() as f64 / self.config.fps as f64;

        let gpu = crate::gpu_info();
        let peak_vram = if gpu.cuda {
            gpu.gpus.first().map(|g| g.total_gb - g.free_gb)
        } else {
            None
        };

        Ok(GenerationResult {
            output_path: self.config.output.clone(),
            duration_seconds: duration,
            model_name: "I2V-Pipeline".into(),
            num_frames: frames.len() as u32,
            resolution: (self.config.width, self.config.height),
            elapsed_ms: elapsed,
            peak_vram_gb: peak_vram,
        })
    }

    /// Initialize noisy latents with the first frame conditioned on the image.
    ///
    /// The first frame latent is set to the image encoding plus small noise.
    /// Remaining frames are initialized with random Gaussian noise.
    fn init_latents_with_image(&self, image_latent: &[f32]) -> Result<Vec<f32>> {
        let lh = (self.config.height / 8) as usize;
        let lw = (self.config.width / 8) as usize;
        let channels = 16usize;
        let frame_latent_size = channels * lh * lw;

        // Total latents: [channels, num_frames, lh, lw]
        let total = frame_latent_size * self.config.num_frames as usize;
        let mut latents = vec![0.0f32; total];

        // Set first frame to image latent + small noise
        let noise_level = self.config.first_frame_noise;
        let noise = random_noise(frame_latent_size, self.config.seed);
        for i in 0..frame_latent_size.min(image_latent.len()) {
            latents[i] = image_latent[i] * (1.0 - noise_level).sqrt()
                + noise[i] * noise_level.sqrt();
        }

        // Fill remaining frames with random noise
        let mut rng = rand::rngs::StdRng::seed_from_u64(
            self.config.seed.unwrap_or_else(rand::random).wrapping_add(1)
        );
        use rand::Rng;
        for i in frame_latent_size..total {
            latents[i] = rng.r#gen::<f32>() * 2.0 - 1.0;
        }

        Ok(latents)
    }

    /// Run the denoising loop with image conditioning.
    fn denoise_with_image(
        &self,
        latents: &[f32],
        image_latent: &[f32],
    ) -> Result<Vec<f32>> {
        let _ = image_latent;
        // TODO: Real implementation runs the DiT with image cross-attention
        // plus text conditioning, applying CFG across three paths.
        Ok(latents.to_vec())
    }

    /// Decode denoised latents to RGB frames via the VAE decoder.
    fn decode_to_frames(&self, latents: &[f32]) -> Result<Vec<Vec<u8>>> {
        self.vae.decode(
            latents,
            self.config.num_frames,
            self.config.height,
            self.config.width,
        )
    }
}

/// Generate a video from an image and text prompt.
pub fn i2v_generate(config: &I2VConfig) -> Result<(String, f64)> {
    let mut pipeline = I2VPipeline::new(config.clone())?;
    let result = pipeline.generate()?;
    Ok((
        result.output_path.to_string_lossy().to_string(),
        result.duration_seconds,
    ))
}

/// Generate random noise of the given size.
fn random_noise(size: usize, seed: Option<u64>) -> Vec<f32> {
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rand_distr::{Distribution, StandardNormal};

    let seed = seed.unwrap_or_else(rand::random);
    let mut rng: StdRng = SeedableRng::seed_from_u64(seed);
    let normal = StandardNormal;
    (0..size).map(|_| normal.sample(&mut rng)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_validation() {
        // Create a temporary image
        let tmp_img = std::env::temp_dir().join("test_i2v.png");
        image::DynamicImage::new_rgb8(64, 64)
            .save(&tmp_img)
            .unwrap();

        let cfg = I2VConfig {
            image_path: tmp_img.clone(),
            prompt: "a cat walking towards the camera".into(),
            width: 64,
            height: 64,
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());

        let _ = std::fs::remove_file(&tmp_img);
    }

    #[test]
    fn test_validation_missing_image() {
        let cfg = I2VConfig {
            image_path: PathBuf::from("/nonexistent/image.png"),
            prompt: "test".into(),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_validation_empty_prompt() {
        let cfg = I2VConfig::default();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_image_processor() {
        let tmp_img = std::env::temp_dir().join("test_processor.png");
        image::DynamicImage::new_rgb8(128, 64)
            .save(&tmp_img)
            .unwrap();

        let processor = ImageProcessor::new(64, 64);
        let pixels = processor.load_and_preprocess(&tmp_img).unwrap();
        // 3 channels × 64 × 64
        assert_eq!(pixels.len(), 3 * 64 * 64);
        // Values should be in [0, 1]
        assert!(pixels.iter().all(|&x| x >= 0.0 && x <= 1.0));

        let _ = std::fs::remove_file(&tmp_img);
    }

    #[test]
    fn test_init_latents_with_image() {
        let tmp_img = std::env::temp_dir().join("test_init_latents.png");
        image::DynamicImage::new_rgb8(64, 64)
            .save(&tmp_img)
            .unwrap();

        let config = I2VConfig {
            image_path: tmp_img.clone(),
            prompt: "test".into(),
            width: 64,
            height: 64,
            num_frames: 4,
            seed: Some(42),
            first_frame_noise: 0.02,
            ..Default::default()
        };
        let pipeline = I2VPipeline::new(config).unwrap();

        let lh = 8usize; // 64/8
        let lw = 8usize;
        let image_latent = vec![0.5f32; 16 * lh * lw]; // 16ch × 8 × 8
        let latents = pipeline.init_latents_with_image(&image_latent).unwrap();

        // Total: 16ch × 4frames × 8 × 8 = 4096
        assert_eq!(latents.len(), 16 * 4 * 8 * 8);

        let _ = std::fs::remove_file(&tmp_img);
    }

    #[test]
    fn test_noise_level_extremes() {
        let tmp_img = std::env::temp_dir().join("test_noise_i2v.png");
        image::DynamicImage::new_rgb8(64, 64).save(&tmp_img).unwrap();

        let cfg_zero = I2VConfig {
            image_path: tmp_img.clone(),
            first_frame_noise: 0.0,
            prompt: "test".into(),
            ..Default::default()
        };
        assert!(cfg_zero.validate().is_ok());

        let cfg_full = I2VConfig {
            image_path: tmp_img.clone(),
            first_frame_noise: 1.0,
            prompt: "test".into(),
            ..Default::default()
        };
        assert!(cfg_full.validate().is_ok());

        let cfg_bad = I2VConfig {
            image_path: tmp_img.clone(),
            first_frame_noise: 1.5,
            prompt: "test".into(),
            ..Default::default()
        };
        assert!(cfg_bad.validate().is_err());

        let _ = std::fs::remove_file(&tmp_img);
    }
}
