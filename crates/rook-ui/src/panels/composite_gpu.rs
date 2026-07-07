//! GPU compositor bridge — uploads decoded frames from the CPU `TextureBank`
//! to wgpu textures, runs the `rook-renderer` Compositor (transform + blend +
//! mask on the GPU), and exposes the composited frame as an `egui::TextureId`
//! that the preview panel paints directly. No per-pixel CPU composite, no
//! per-frame `ColorImage` upload.
//!
//! Per-layer effects run as WGSL passes inside the compositor (at canvas
//! resolution, after the quad transform) for every GPU-supported shader.
//! Only the shaders the effect engine doesn't cover (glow, curves, wheels,
//! LUT, text, timecode) are still applied CPU-side to the source pixels
//! before upload. To preserve chain order, the CPU prefix runs up to the
//! *last* unsupported pass; everything after it executes on the GPU.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use eframe::egui_wgpu::RenderState;
use rook_renderer::compositor::{
    Compositor, EffectPassDescriptor, EffectUniformValueDescriptor, FrameDescriptor,
    FrameItemDescriptor,
};
use rook_renderer::effects::is_gpu_shader;

use super::composite_cpu::{apply_effect_cpu, TextureBank};

/// All compositor textures use sRGB so sampling/blending happens in linear
/// space and egui re-encodes correctly on present.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

pub struct GpuComposite {
    compositor: Compositor,
    /// `(bank version, effect param hash)` last uploaded per texture id.
    uploaded: HashMap<String, (u64, u64)>,
    /// Registered egui texture for the composited output + its size.
    egui_texture: Option<(egui::TextureId, (u32, u32))>,
    /// Previous frame's output texture — recycled into the compositor's
    /// render-target pool at the start of the next composite.
    prev_output: Option<wgpu::Texture>,
}

impl GpuComposite {
    pub fn new(rs: &RenderState) -> Self {
        Self {
            compositor: Compositor::new(&rs.device, FORMAT),
            uploaded: HashMap::new(),
            egui_texture: None,
            prev_output: None,
        }
    }

    /// Composite `desc` on the GPU and return the egui texture to paint.
    /// Returns None if a referenced texture is missing from the bank.
    pub fn composite(
        &mut self,
        rs: &RenderState,
        desc: &FrameDescriptor,
        bank: &TextureBank,
    ) -> Option<egui::TextureId> {
        // Clone so CPU-applied passes can be stripped — the compositor must
        // only see the GPU suffix, or it would re-apply them.
        let mut desc = desc.clone();
        for item in &mut desc.items {
            let FrameItemDescriptor::Layer(layer) = item else {
                continue;
            };
            let (cpu_passes, gpu_passes) = split_passes(&layer.effect_pass_groups);
            self.upload_layer_source(rs, &layer.texture_id, &cpu_passes, bank)?;
            layer.effect_pass_groups = if gpu_passes.is_empty() {
                vec![]
            } else {
                vec![gpu_passes]
            };
            if let Some(mask) = &layer.mask {
                self.upload_plain(rs, &mask.texture_id, bank)?;
            }
        }

        // Previous output is no longer sampled by egui after this composite
        // re-binds the texture id below — safe to reuse as a render target.
        if let Some(prev) = self.prev_output.take() {
            self.compositor.recycle(prev);
        }

        let output = self
            .compositor
            .render_frame(&rs.device, &rs.queue, &desc)
            .map_err(|e| tracing::warn!("[gpu-composite] render_frame failed: {e}"))
            .ok()?;
        let view = output.create_view(&wgpu::TextureViewDescriptor::default());
        self.prev_output = Some(output);

        let mut renderer = rs.renderer.write();
        let id = match self.egui_texture {
            Some((id, size)) if size == (desc.width, desc.height) => {
                renderer.update_egui_texture_from_wgpu_texture(
                    &rs.device,
                    &view,
                    wgpu::FilterMode::Linear,
                    id,
                );
                id
            }
            _ => {
                if let Some((old_id, _)) = self.egui_texture.take() {
                    renderer.free_texture(&old_id);
                }
                let id = renderer.register_native_texture(
                    &rs.device,
                    &view,
                    wgpu::FilterMode::Linear,
                );
                self.egui_texture = Some((id, (desc.width, desc.height)));
                id
            }
        };
        Some(id)
    }

    /// Read back the most recent composited frame as tightly-packed RGBA8
    /// (for the scopes overlay). Blocking GPU copy — call only while scopes
    /// are visible.
    pub fn read_output_pixels(&self, rs: &RenderState) -> Option<(Vec<u8>, u32, u32)> {
        let tex = self.prev_output.as_ref()?;
        let pixels = self.compositor.read_pixels(&rs.device, &rs.queue, tex);
        Some((pixels, tex.width(), tex.height()))
    }

    /// Upload a layer's source texture, applying the CPU-only effect prefix
    /// first. Skipped when neither the decoded pixels nor the CPU effect
    /// params changed (GPU passes don't touch the uploaded pixels, so their
    /// param changes never force a re-upload).
    fn upload_layer_source(
        &mut self,
        rs: &RenderState,
        texture_id: &str,
        cpu_passes: &[EffectPassDescriptor],
        bank: &TextureBank,
    ) -> Option<()> {
        let stored = bank.get(texture_id)?;
        let fx_hash = effect_hash(cpu_passes);
        if self.uploaded.get(texture_id) == Some(&(stored.version, fx_hash))
            && self.compositor.textures.get(texture_id).is_some()
        {
            return Some(());
        }

        let w = stored.width as usize;
        let h = stored.height as usize;
        let data: Cow<[u8]> = if cpu_passes.is_empty() {
            Cow::Borrowed(&stored.data)
        } else {
            let mut px = stored.data.clone();
            for pass in cpu_passes {
                apply_effect_cpu(&mut px, pass, w, h);
            }
            Cow::Owned(px)
        };

        self.write_texture(rs, texture_id, &data, stored.width, stored.height);
        self.uploaded
            .insert(texture_id.to_string(), (stored.version, fx_hash));
        Some(())
    }

    /// Upload a texture with no effect processing (masks).
    fn upload_plain(&mut self, rs: &RenderState, id: &str, bank: &TextureBank) -> Option<()> {
        let stored = bank.get(id)?;
        if self.uploaded.get(id) == Some(&(stored.version, 0))
            && self.compositor.textures.get(id).is_some()
        {
            return Some(());
        }
        self.write_texture(rs, id, &stored.data, stored.width, stored.height);
        self.uploaded.insert(id.to_string(), (stored.version, 0));
        Some(())
    }

    /// Upload raw RGBA bytes as a compositor texture, bypassing the CPU
    /// TextureBank. Used for MLT frame-pull where frames arrive directly from
    /// the MLT pipeline as CPU-side RGBA — no need to round-trip through
    /// `TextureBank` since they're already the final processed pixels.
    pub fn upload_raw(
        &mut self,
        rs: &RenderState,
        texture_id: &str,
        rgba: &[u8],
        width: u32,
        height: u32,
    ) {
        // Version 0 means "always accept" — no caching comparison
        let version = 0u64;
        if self.uploaded.get(texture_id) == Some(&(version, 0))
            && self.compositor.textures.get(texture_id).is_some()
        {
            // Already uploaded with same version for this frame — skip
            return;
        }
        self.write_texture(rs, texture_id, rgba, width, height);
        self.uploaded.insert(texture_id.to_string(), (version, 0));
    }

    /// Create (if needed) and fill the wgpu texture for `id`.
    fn write_texture(&mut self, rs: &RenderState, id: &str, rgba: &[u8], w: u32, h: u32) {
        let needs_create = self
            .compositor
            .textures
            .get(id)
            .map(|t| t.width() != w || t.height() != h)
            .unwrap_or(true);
        if needs_create {
            let tex = rs.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("gpu-composite-source"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            self.compositor.textures.upsert(id.to_string(), tex);
        }
        let tex = self.compositor.textures.get(id).expect("just inserted");
        rs.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }
}

/// Split a layer's flattened effect chain into the CPU-applied prefix and
/// the GPU-executed suffix. The prefix ends at the last shader the WGSL
/// engine doesn't support, so chain order is preserved.
fn split_passes(
    groups: &[Vec<EffectPassDescriptor>],
) -> (Vec<EffectPassDescriptor>, Vec<EffectPassDescriptor>) {
    let flat: Vec<EffectPassDescriptor> = groups.iter().flatten().cloned().collect();
    let split = flat
        .iter()
        .rposition(|p| !is_gpu_shader(&p.shader))
        .map_or(0, |i| i + 1);
    let gpu = flat[split..].to_vec();
    let mut cpu = flat;
    cpu.truncate(split);
    (cpu, gpu)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(shader: &str) -> EffectPassDescriptor {
        EffectPassDescriptor {
            shader: shader.to_string(),
            uniforms: HashMap::new(),
        }
    }

    #[test]
    fn split_keeps_order_cpu_prefix_gpu_suffix() {
        // blur(GPU) → text(CPU-only) → brightness(GPU): the GPU can only
        // take the suffix after the last unsupported pass, or order breaks.
        let groups = vec![vec![pass("gaussian-blur"), pass("text-overlay"), pass("brightness")]];
        let (cpu, gpu) = split_passes(&groups);
        assert_eq!(
            cpu.iter().map(|p| p.shader.as_str()).collect::<Vec<_>>(),
            ["gaussian-blur", "text-overlay"]
        );
        assert_eq!(gpu.len(), 1);
        assert_eq!(gpu[0].shader, "brightness");

        // All-GPU chain (incl. multi-pass + LUT shaders): nothing on CPU.
        let groups = vec![vec![
            pass("brightness"),
            pass("glow"),
            pass("color-curves"),
            pass("lut3d"),
        ]];
        let (cpu, gpu) = split_passes(&groups);
        assert!(cpu.is_empty());
        assert_eq!(gpu.len(), 4);

        // All-CPU chain: GPU gets nothing.
        let groups = vec![vec![pass("text-overlay"), pass("timecode")]];
        let (cpu, gpu) = split_passes(&groups);
        assert_eq!(cpu.len(), 2);
        assert!(gpu.is_empty());

        let (cpu, gpu) = split_passes(&[]);
        assert!(cpu.is_empty() && gpu.is_empty());
    }

    #[test]
    fn effect_hash_ignores_gpu_only_changes_after_split() {
        let groups = vec![vec![pass("text-overlay"), pass("brightness")]];
        let (cpu, _) = split_passes(&groups);
        let h1 = effect_hash(&cpu);

        // Changing the GPU-suffix pass must not affect the upload hash.
        let mut groups2 = groups.clone();
        groups2[0][1]
            .uniforms
            .insert("amount".into(), EffectUniformValueDescriptor::Number(0.5));
        let (cpu2, _) = split_passes(&groups2);
        assert_eq!(h1, effect_hash(&cpu2));

        // Changing the CPU-prefix pass must invalidate it.
        let mut groups3 = groups.clone();
        groups3[0][0]
            .uniforms
            .insert("text".into(), EffectUniformValueDescriptor::Vector(vec![72.0, 105.0]));
        let (cpu3, _) = split_passes(&groups3);
        assert_ne!(h1, effect_hash(&cpu3));
    }
}

/// Hash the CPU-applied effect prefix so param tweaks invalidate the
/// upload cache.
fn effect_hash(passes: &[EffectPassDescriptor]) -> u64 {
    if passes.is_empty() {
        return 0;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for pass in passes {
        pass.shader.hash(&mut hasher);
        let mut keys: Vec<_> = pass.uniforms.keys().collect();
        keys.sort();
        for k in keys {
            k.hash(&mut hasher);
            match &pass.uniforms[k] {
                EffectUniformValueDescriptor::Number(n) => n.to_bits().hash(&mut hasher),
                EffectUniformValueDescriptor::Vector(v) => {
                    v.iter().for_each(|n| n.to_bits().hash(&mut hasher))
                }
            }
        }
    }
    hasher.finish()
}
