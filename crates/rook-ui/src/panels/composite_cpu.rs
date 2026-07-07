//! CPU compositor — mirrors the GPU shader logic for quad transforms,
//! 17 blend modes, and alpha compositing.
//!
//! Uses the same `FrameDescriptor` / `LayerDescriptor` types as the GPU
//! compositor. When wgpu device access is wired into the eframe paint
//! callback, this module can be replaced with the GPU pipeline.

use rook_renderer::compositor::{
    BlendMode, EffectPassDescriptor, EffectUniformValueDescriptor, FrameDescriptor,
    FrameItemDescriptor, LayerDescriptor,
};

/// Composite a frame descriptor into a single RGBA buffer (CPU).
///
/// Returns RGBA bytes in row-major order (width × height × 4).
pub fn composite_frame_cpu(frame: &FrameDescriptor, textures: &TextureBank) -> Vec<u8> {
    let w = frame.width.max(1) as usize;
    let h = frame.height.max(1) as usize;
    let size = w * h * 4;
    // Scene buffer: premultiplied RGBA, starting with clear color
    let mut scene = vec![0u8; size];

    // Fill with clear color
    let [cr, cg, cb, ca] = frame.clear.color;
    let cr8 = (cr * 255.0).clamp(0.0, 255.0) as u8;
    let cg8 = (cg * 255.0).clamp(0.0, 255.0) as u8;
    let cb8 = (cb * 255.0).clamp(0.0, 255.0) as u8;
    let ca8 = (ca * 255.0).clamp(0.0, 255.0) as u8;
    for i in (0..size).step_by(4) {
        scene[i] = cr8;
        scene[i + 1] = cg8;
        scene[i + 2] = cb8;
        scene[i + 3] = ca8;
    }

    for item in &frame.items {
        match item {
            FrameItemDescriptor::Layer(layer) => {
                let layer_rgba = render_layer_cpu(layer, textures, w, h);
                blend_onto_cpu(&mut scene, &layer_rgba, layer.blend_mode, w, h);
            }
            FrameItemDescriptor::SceneEffect { .. } => {
                // Scene effects not yet implemented in CPU path
            }
        }
    }

    scene
}

/// Renders a single layer: fetches source texture, applies quad transform + effects + opacity.
fn render_layer_cpu(
    layer: &LayerDescriptor,
    textures: &TextureBank,
    canvas_w: usize,
    canvas_h: usize,
) -> Vec<u8> {
    let src = match textures.get(&layer.texture_id) {
        Some(tex) => {
            // eprintln!("[compositor] layer '{}' texture found: {}x{} opacity={}", ...);
            tex
        }
        None => {
            eprintln!(
                "[compositor] layer '{}' texture NOT FOUND — rendering transparent",
                layer.texture_id
            );
            return vec![0u8; canvas_w * canvas_h * 4];
        }
    };

    let mut out = vec![0u8; canvas_w * canvas_h * 4];
    let opacity = layer.opacity.clamp(0.0, 1.0);

    // Precompute inverse transform parameters
    let cx = layer.transform.center_x as f32;
    let cy = layer.transform.center_y as f32;
    let size_w = layer.transform.width;
    let size_h = layer.transform.height;
    let rot_rad = layer.transform.rotation_degrees.to_radians();
    let cos_r = rot_rad.cos();
    let sin_r = rot_rad.sin();
    let flip_x = layer.transform.flip_x;
    let flip_y = layer.transform.flip_y;

    for py in 0..canvas_h {
        for px in 0..canvas_w {
            let idx = (py * canvas_w + px) * 4;

            // Map output pixel to source space (inverse quad transform)
            let dx = px as f32 - cx;
            let dy = py as f32 - cy;

            // Inverse rotation
            let rx = dx * cos_r + dy * sin_r;
            let ry = -dx * sin_r + dy * cos_r;

            // Inverse scale — map from output quad size to source texture size
            let u = if size_w > 0.0 { rx / size_w + 0.5 } else { 0.5 };
            let v = if size_h > 0.0 { ry / size_h + 0.5 } else { 0.5 };

            // Flip
            let u = if flip_x { 1.0 - u } else { u };
            let v = if flip_y { 1.0 - v } else { v };

            // Out of bounds → transparent
            if u < 0.0 || u >= 1.0 || v < 0.0 || v >= 1.0 {
                out[idx] = 0;
                out[idx + 1] = 0;
                out[idx + 2] = 0;
                out[idx + 3] = 0;
                continue;
            }

            // Sample source texture — pass normalized [0,1) coords directly.
            // sample_bilinear internally multiplies by texture width/height.
            let (r, g, b, a) = sample_bilinear(src, u, v);

            out[idx] = r;
            out[idx + 1] = g;
            out[idx + 2] = b;
            out[idx + 3] = a;
        }
    }

    // ── Apply effect passes (CPU) ──────────────────────────────────────
    for group in &layer.effect_pass_groups {
        for pass in group {
            apply_effect_cpu(&mut out, pass, canvas_w, canvas_h);
        }
    }

    // ── Apply opacity ──────────────────────────────────────────────────
    if opacity < 1.0 {
        for i in (0..canvas_w * canvas_h * 4).step_by(4) {
            let a = out[i + 3] as f32 * opacity;
            out[i + 3] = a as u8;
        }
    }

    out
}

/// Bilinear sample from a texture (preserves alpha).
fn sample_bilinear(tex: &StoredTexture, u: f32, v: f32) -> (u8, u8, u8, u8) {
    // Guard against zero-size textures (decoder not yet ready).
    if tex.width == 0 || tex.height == 0 || tex.data.is_empty() {
        return (0, 0, 0, 0);
    }
    let w = tex.width as f32;
    let h = tex.height as f32;
    let x = u * w - 0.5;
    let y = v * h - 0.5;
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let get = |px: i32, py: i32| -> (f32, f32, f32, f32) {
        let px = px.clamp(0, tex.width as i32 - 1) as usize;
        let py = py.clamp(0, tex.height as i32 - 1) as usize;
        let si = (py * tex.width as usize + px) * 4;
        if si + 3 < tex.data.len() {
            (
                tex.data[si] as f32,
                tex.data[si + 1] as f32,
                tex.data[si + 2] as f32,
                tex.data[si + 3] as f32,
            )
        } else {
            (0.0, 0.0, 0.0, 0.0)
        }
    };

    let (r00, g00, b00, a00) = get(x0, y0);
    let (r10, g10, b10, a10) = get(x0 + 1, y0);
    let (r01, g01, b01, a01) = get(x0, y0 + 1);
    let (r11, g11, b11, a11) = get(x0 + 1, y0 + 1);

    let r = (r00 * (1.0 - fx) * (1.0 - fy)
        + r10 * fx * (1.0 - fy)
        + r01 * (1.0 - fx) * fy
        + r11 * fx * fy) as u8;
    let g = (g00 * (1.0 - fx) * (1.0 - fy)
        + g10 * fx * (1.0 - fy)
        + g01 * (1.0 - fx) * fy
        + g11 * fx * fy) as u8;
    let b = (b00 * (1.0 - fx) * (1.0 - fy)
        + b10 * fx * (1.0 - fy)
        + b01 * (1.0 - fx) * fy
        + b11 * fx * fy) as u8;
    let a = (a00 * (1.0 - fx) * (1.0 - fy)
        + a10 * fx * (1.0 - fy)
        + a01 * (1.0 - fx) * fy
        + a11 * fx * fy) as u8;

    (r, g, b, a)
}

/// Blend a layer onto the scene using the specified blend mode.
/// Both buffers are in straight (non-premultiplied) RGBA.
fn blend_onto_cpu(scene: &mut [u8], layer: &[u8], mode: BlendMode, w: usize, h: usize) {
    for i in (0..w * h * 4).step_by(4) {
        let lr = layer[i] as f32 / 255.0;
        let lg = layer[i + 1] as f32 / 255.0;
        let lb = layer[i + 2] as f32 / 255.0;
        let la = layer[i + 3] as f32 / 255.0;

        let sr = scene[i] as f32 / 255.0;
        let sg = scene[i + 1] as f32 / 255.0;
        let sb = scene[i + 2] as f32 / 255.0;
        let sa = scene[i + 3] as f32 / 255.0;

        // Blend RGB using the selected mode
        let blended_rgb = blend_rgb(mode, lr, lg, lb, sr, sg, sb);

        // Alpha compositing: over operator
        let out_a = la + sa * (1.0 - la);
        let out_r = if out_a > 0.0 {
            (blended_rgb.0 * la + sr * sa * (1.0 - la)) / out_a
        } else {
            0.0
        };
        let out_g = if out_a > 0.0 {
            (blended_rgb.1 * la + sg * sa * (1.0 - la)) / out_a
        } else {
            0.0
        };
        let out_b = if out_a > 0.0 {
            (blended_rgb.2 * la + sb * sa * (1.0 - la)) / out_a
        } else {
            0.0
        };

        scene[i] = (out_r * 255.0).clamp(0.0, 255.0) as u8;
        scene[i + 1] = (out_g * 255.0).clamp(0.0, 255.0) as u8;
        scene[i + 2] = (out_b * 255.0).clamp(0.0, 255.0) as u8;
        scene[i + 3] = (out_a * 255.0).clamp(0.0, 255.0) as u8;
    }
}

/// Blend two RGB values using the specified blend mode.
/// Returns blended (r, g, b).
fn blend_rgb(
    mode: BlendMode,
    lr: f32,
    lg: f32,
    lb: f32,
    sr: f32,
    sg: f32,
    sb: f32,
) -> (f32, f32, f32) {
    match mode {
        BlendMode::Normal => (lr, lg, lb),
        BlendMode::Darken => (lr.min(sr), lg.min(sg), lb.min(sb)),
        BlendMode::Multiply => (lr * sr, lg * sg, lb * sb),
        BlendMode::ColorBurn => {
            let r = if lr > 0.0 {
                1.0 - ((1.0 - sr) / lr).min(1.0)
            } else {
                0.0
            };
            let g = if lg > 0.0 {
                1.0 - ((1.0 - sg) / lg).min(1.0)
            } else {
                0.0
            };
            let b = if lb > 0.0 {
                1.0 - ((1.0 - sb) / lb).min(1.0)
            } else {
                0.0
            };
            (r, g, b)
        }
        BlendMode::Lighten => (lr.max(sr), lg.max(sg), lb.max(sb)),
        BlendMode::Screen => (
            1.0 - (1.0 - lr) * (1.0 - sr),
            1.0 - (1.0 - lg) * (1.0 - sg),
            1.0 - (1.0 - lb) * (1.0 - sb),
        ),
        BlendMode::PlusLighter => ((lr + sr).min(1.0), (lg + sg).min(1.0), (lb + sb).min(1.0)),
        BlendMode::ColorDodge => {
            let r = if lr < 1.0 {
                (sr / (1.0 - lr)).min(1.0)
            } else {
                1.0
            };
            let g = if lg < 1.0 {
                (sg / (1.0 - lg)).min(1.0)
            } else {
                1.0
            };
            let b = if lb < 1.0 {
                (sb / (1.0 - lb)).min(1.0)
            } else {
                1.0
            };
            (r, g, b)
        }
        BlendMode::Overlay => {
            let r = if sr < 0.5 {
                2.0 * lr * sr
            } else {
                1.0 - 2.0 * (1.0 - lr) * (1.0 - sr)
            };
            let g = if sg < 0.5 {
                2.0 * lg * sg
            } else {
                1.0 - 2.0 * (1.0 - lg) * (1.0 - sg)
            };
            let b = if sb < 0.5 {
                2.0 * lb * sb
            } else {
                1.0 - 2.0 * (1.0 - lb) * (1.0 - sb)
            };
            (r, g, b)
        }
        BlendMode::SoftLight => {
            let soft = |a: f32, b: f32| {
                if a < 0.5 {
                    b - (1.0 - 2.0 * a) * b * (1.0 - b)
                } else {
                    b + (2.0 * a - 1.0)
                        * ((if b < 0.25 {
                            ((16.0 * b - 12.0) * b + 4.0) * b
                        } else {
                            b.sqrt()
                        }) - b)
                }
            };
            (soft(lr, sr), soft(lg, sg), soft(lb, sb))
        }
        BlendMode::HardLight => {
            let hard = |a: f32, b: f32| {
                if a < 0.5 {
                    2.0 * a * b
                } else {
                    1.0 - 2.0 * (1.0 - a) * (1.0 - b)
                }
            };
            (hard(lr, sr), hard(lg, sg), hard(lb, sb))
        }
        BlendMode::Difference => ((lr - sr).abs(), (lg - sg).abs(), (lb - sb).abs()),
        BlendMode::Exclusion => (
            sr + lr - 2.0 * sr * lr,
            sg + lg - 2.0 * sg * lg,
            sb + lb - 2.0 * sb * lb,
        ),
        BlendMode::Hue => {
            let (lh, ls, ll) = rgb_to_hsl(lr, lg, lb);
            let (_, sb_sat, sb_lum) = rgb_to_hsl(sr, sg, sb);
            hsl_to_rgb(lh, sb_sat, sb_lum)
        }
        BlendMode::Saturation => {
            let (lh, ls, ll) = rgb_to_hsl(lr, lg, lb);
            let (sb_h, _, sb_l) = rgb_to_hsl(sr, sg, sb);
            hsl_to_rgb(sb_h, ls, sb_l)
        }
        BlendMode::Color => {
            let (lh, ls, ll) = rgb_to_hsl(lr, lg, lb);
            let (_, _, sb_l) = rgb_to_hsl(sr, sg, sb);
            hsl_to_rgb(lh, ls, sb_l)
        }
        BlendMode::Luminosity => {
            let (lh, ls, ll) = rgb_to_hsl(lr, lg, lb);
            let (sb_h, sb_s, _) = rgb_to_hsl(sr, sg, sb);
            hsl_to_rgb(sb_h, sb_s, ll)
        }
    }
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;

    if (max - min).abs() < 0.0001 {
        return (0.0, 0.0, l);
    }

    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };

    let h = if max == r {
        (g - b) / d + (if g < b { 6.0 } else { 0.0 })
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    } / 6.0;

    (h, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    if s == 0.0 {
        return (l, l, l);
    }

    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;

    let hue_to_rgb = |p: f32, q: f32, t: f32| -> f32 {
        let t = if t < 0.0 {
            t + 1.0
        } else if t > 1.0 {
            t - 1.0
        } else {
            t
        };
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };

    (
        hue_to_rgb(p, q, h + 1.0 / 3.0),
        hue_to_rgb(p, q, h),
        hue_to_rgb(p, q, h - 1.0 / 3.0),
    )
}

// ── Texture bank ──────────────────────────────────────────────────

/// Stores decoded RGBA textures keyed by ID string.
pub struct TextureBank {
    textures: std::collections::HashMap<String, StoredTexture>,
    pub generation: u64,
}

pub struct StoredTexture {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Bank generation at last upsert — lets the GPU path skip re-uploads.
    pub version: u64,
}

impl TextureBank {
    pub fn new() -> Self {
        Self {
            textures: std::collections::HashMap::new(),
            generation: 0,
        }
    }

    pub fn upsert(&mut self, id: String, data: Vec<u8>, width: u32, height: u32) {
        self.generation = self.generation.wrapping_add(1);
        self.textures.insert(
            id,
            StoredTexture {
                data,
                width,
                height,
                version: self.generation,
            },
        );
    }

    pub fn get(&self, id: &str) -> Option<&StoredTexture> {
        self.textures.get(id)
    }

    pub fn clear(&mut self) {
        self.textures.clear();
    }
}

impl Default for TextureBank {
    fn default() -> Self {
        Self::new()
    }
}

// ── CPU effect application ────────────────────────────────────────────────

/// Apply a single effect pass to an RGBA pixel buffer in-place.
pub(crate) fn apply_effect_cpu(pixels: &mut [u8], pass: &EffectPassDescriptor, w: usize, h: usize) {
    match pass.shader.as_str() {
        "brightness" => {
            let amt = get_uniform_f32(pass, "amount", 0.0);
            apply_brightness(pixels, amt, w, h);
        }
        "contrast" => {
            let amt = get_uniform_f32(pass, "amount", 0.0);
            apply_contrast(pixels, amt, w, h);
        }
        "saturation" => {
            let amt = get_uniform_f32(pass, "amount", 0.0);
            apply_saturation(pixels, amt, w, h);
        }
        "exposure" => {
            let amt = get_uniform_f32(pass, "amount", 0.0);
            apply_exposure(pixels, amt, w, h);
        }
        "hue-rotate" => {
            let deg = get_uniform_f32(pass, "degrees", 0.0);
            apply_hue_rotate(pixels, deg, w, h);
        }
        "color-balance" => {
            let r = get_uniform_f32(pass, "red", 0.0);
            let g = get_uniform_f32(pass, "green", 0.0);
            let b = get_uniform_f32(pass, "blue", 0.0);
            apply_color_balance(pixels, r, g, b, w, h);
        }
        "gaussian-blur" => {
            let sigma = get_uniform_f32(pass, "sigma", 5.0);
            let dir = get_uniform_vec2_or(pass, "direction", [1.0, 1.0]);
            apply_gaussian_blur(pixels, sigma, dir[0] > 0.5, dir[1] > 0.5, w, h);
        }
        "sharpen" => {
            let amt = get_uniform_f32(pass, "amount", 0.5);
            apply_sharpen(pixels, amt, w, h);
        }
        "vignette" => {
            let strength = get_uniform_f32(pass, "strength", 0.5);
            apply_vignette(pixels, strength, w, h);
        }
        "film-grain" => {
            let amt = get_uniform_f32(pass, "amount", 0.1);
            apply_film_grain(pixels, amt, w, h);
        }
        "chroma-key" => {
            let key_hue = get_uniform_f32(pass, "key_hue", 120.0);
            let tolerance = get_uniform_f32(pass, "tolerance", 30.0);
            apply_chroma_key(pixels, key_hue, tolerance, w, h);
        }
        "glow" => {
            let radius = get_uniform_f32(pass, "radius", 10.0);
            let intensity = get_uniform_f32(pass, "intensity", 0.5);
            apply_glow(pixels, radius, intensity, w, h);
        }
        "luma-key" => {
            let threshold = get_uniform_f32(pass, "threshold", 0.5);
            let tolerance = get_uniform_f32(pass, "tolerance", 0.1);
            apply_luma_key(pixels, threshold, tolerance, w, h);
        }
        "distort" => {
            let k1 = get_uniform_f32(pass, "k1", 0.0);
            let k2 = get_uniform_f32(pass, "k2", 0.0);
            apply_distort(pixels, k1, k2, w, h);
        }
        "noise" => {
            let amount = get_uniform_f32(pass, "amount", 0.05);
            let mono = get_uniform_f32(pass, "monochrome", 0.0) > 0.5;
            let seed = get_uniform_f32(pass, "seed", 0.0) as u32;
            apply_noise(pixels, amount, mono, seed, w, h);
        }
        "color-curves" => {
            apply_color_curves(pixels, pass, w, h);
        }
        "color-wheels" => {
            apply_color_wheels(pixels, pass, w, h);
        }
        "lut3d" => {
            let path: String = get_uniform_vec(pass, "lut_path")
                .iter()
                .filter_map(|&c| char::from_u32(c as u32))
                .collect();
            apply_lut3d(pixels, &path, w, h);
        }
        "text-overlay" => {
            let text: String = get_uniform_vec(pass, "text")
                .iter()
                .filter_map(|&c| char::from_u32(c as u32))
                .collect();
            let font_size = get_uniform_f32(pass, "font_size", 24.0);
            // Anchor 0.5 = vertically centered
            draw_text_on_rgba(pixels, &text, font_size, 0.5, [255, 255, 255], w, h);
        }
        "timecode" => {
            let font_size = get_uniform_f32(pass, "font_size", 24.0);
            let position = get_uniform_f32(pass, "position", 2.0);
            let frame = get_uniform_f32(pass, "frame", 0.0) as i64;
            let fps = get_uniform_f32(pass, "fps", 30.0).max(1.0) as f64;
            let total_secs = frame as f64 / fps;
            let hh = (total_secs / 3600.0) as i64;
            let mm = ((total_secs / 60.0) as i64) % 60;
            let ss = (total_secs as i64) % 60;
            let ff = frame - ((total_secs as i64) as f64 * fps) as i64;
            let tc = format!("{hh:02}:{mm:02}:{ss:02}:{ff:02}");
            let anchor = match position as i32 {
                0 => 0.08, // top
                1 => 0.5,  // center
                _ => 0.92, // bottom
            };
            draw_text_on_rgba(pixels, &tc, font_size, anchor, [255, 255, 255], w, h);
        }
        _ => {} // Unknown shader — no-op
    }
}

fn get_uniform_f32(pass: &EffectPassDescriptor, key: &str, default: f32) -> f32 {
    pass.uniforms
        .get(key)
        .and_then(|v| match v {
            EffectUniformValueDescriptor::Number(n) => Some(*n),
            _ => None,
        })
        .unwrap_or(default)
}

fn get_uniform_vec2_or(pass: &EffectPassDescriptor, key: &str, default: [f32; 2]) -> [f32; 2] {
    pass.uniforms
        .get(key)
        .and_then(|v| match v {
            EffectUniformValueDescriptor::Vector(vec) if vec.len() >= 2 => Some([vec[0], vec[1]]),
            _ => None,
        })
        .unwrap_or(default)
}

fn get_uniform_vec(pass: &EffectPassDescriptor, key: &str) -> Vec<f32> {
    pass.uniforms
        .get(key)
        .and_then(|v| match v {
            EffectUniformValueDescriptor::Vector(vec) => Some(vec.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

// ── Individual effect implementations ─────────────────────────────────────

/// Brightness: add `amount` to each channel. Range -1..1 → -255..255.
fn apply_brightness(pixels: &mut [u8], amount: f32, w: usize, h: usize) {
    let adj = (amount * 255.0) as i16;
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        for ch in 0..3 {
            let val = pixels[i + ch] as i16 + adj;
            pixels[i + ch] = val.clamp(0, 255) as u8;
        }
    }
}

/// Contrast: scale around 128. amount -1..1 → 0..2× contrast.
fn apply_contrast(pixels: &mut [u8], amount: f32, w: usize, h: usize) {
    let factor = 1.0 + amount; // 0=1×, 1=2×, -1=0×
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        for ch in 0..3 {
            let val = (pixels[i + ch] as f32 - 128.0) * factor + 128.0;
            pixels[i + ch] = val.clamp(0.0, 255.0) as u8;
        }
    }
}

/// Saturation: amount -1=grayscale, 0=normal, 1=2× saturation.
fn apply_saturation(pixels: &mut [u8], amount: f32, w: usize, h: usize) {
    let factor = 1.0 + amount;
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        let r = pixels[i] as f32;
        let g = pixels[i + 1] as f32;
        let b = pixels[i + 2] as f32;
        let gray = 0.299 * r + 0.587 * g + 0.114 * b;
        pixels[i] = (gray + (r - gray) * factor).clamp(0.0, 255.0) as u8;
        pixels[i + 1] = (gray + (g - gray) * factor).clamp(0.0, 255.0) as u8;
        pixels[i + 2] = (gray + (b - gray) * factor).clamp(0.0, 255.0) as u8;
    }
}

/// Exposure: 2^amount multiplier. -5..5 stops.
fn apply_exposure(pixels: &mut [u8], amount: f32, w: usize, h: usize) {
    let factor = 2.0f32.powf(amount);
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        for ch in 0..3 {
            let val = pixels[i + ch] as f32 * factor;
            pixels[i + ch] = val.clamp(0.0, 255.0) as u8;
        }
    }
}

/// Hue rotate: shift hue by `degrees` in HSL space.
fn apply_hue_rotate(pixels: &mut [u8], degrees: f32, w: usize, h: usize) {
    if degrees.abs() < 0.01 {
        return;
    }
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        let r = pixels[i] as f32 / 255.0;
        let g = pixels[i + 1] as f32 / 255.0;
        let b = pixels[i + 2] as f32 / 255.0;
        let (h, s, l) = rgb_to_hsl(r, g, b);
        let nh = (h * 360.0 + degrees) % 360.0;
        let nh = if nh < 0.0 { nh + 360.0 } else { nh } / 360.0;
        let (nr, ng, nb) = hsl_to_rgb(nh, s, l);
        pixels[i] = (nr * 255.0).clamp(0.0, 255.0) as u8;
        pixels[i + 1] = (ng * 255.0).clamp(0.0, 255.0) as u8;
        pixels[i + 2] = (nb * 255.0).clamp(0.0, 255.0) as u8;
    }
}

/// Color balance: add `r`, `g`, `b` to each channel. Range -1..1 mapped to -255..255.
fn apply_color_balance(pixels: &mut [u8], r_adj: f32, g_adj: f32, b_adj: f32, w: usize, h: usize) {
    let adj = [
        (r_adj * 255.0) as i16,
        (g_adj * 255.0) as i16,
        (b_adj * 255.0) as i16,
    ];
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        for ch in 0..3 {
            let val = pixels[i + ch] as i16 + adj[ch];
            pixels[i + ch] = val.clamp(0, 255) as u8;
        }
    }
}

/// Gaussian blur: separable box-blur approximation.
fn apply_gaussian_blur(
    pixels: &mut [u8],
    sigma: f32,
    horizontal: bool,
    vertical: bool,
    w: usize,
    h: usize,
) {
    if sigma < 0.5 || (!horizontal && !vertical) {
        return;
    }
    let radius = (sigma * 3.0f32).ceil() as usize;
    let tmp = if horizontal && vertical {
        Some(pixels.to_vec())
    } else {
        None
    };

    if horizontal {
        blur_pass(pixels, &tmp, radius, w, h, true);
    }
    if vertical {
        if horizontal {
            if let Some(ref t) = tmp {
                pixels.copy_from_slice(t);
            }
            blur_pass(pixels, &None, radius, w, h, false);
        } else {
            blur_pass(pixels, &None, radius, w, h, false);
        }
    }
}

fn blur_pass(
    pixels: &mut [u8],
    tmp: &Option<Vec<u8>>,
    radius: usize,
    w: usize,
    h: usize,
    horiz: bool,
) {
    let tmp_slice: Option<&[u8]> = tmp.as_ref().map(|v| v.as_slice());
    let src: &[u8] = match tmp_slice {
        Some(s) => s,
        None => pixels,
    };
    let len = w * h * 4;
    let mut out = vec![0u8; len];
    let kernel_size = radius * 2 + 1;

    for row in 0..h {
        for col in 0..w {
            let idx = (row * w + col) * 4;
            if horiz {
                let mut sum = [0u32; 4];
                let mut count = 0u32;
                for k in 0..kernel_size {
                    let sx = (col + k).wrapping_sub(radius);
                    if sx < w {
                        let si = (row * w + sx) * 4;
                        if si + 3 < len {
                            for ch in 0..4 {
                                sum[ch] += src[si + ch] as u32;
                            }
                            count += 1;
                        }
                    }
                }
                if count > 0 {
                    for ch in 0..4 {
                        out[idx + ch] = (sum[ch] / count) as u8;
                    }
                }
            } else {
                let mut sum = [0u32; 4];
                let mut count = 0u32;
                for k in 0..kernel_size {
                    let sy = (row + k).wrapping_sub(radius);
                    if sy < h {
                        let si = (sy * w + col) * 4;
                        if si + 3 < len {
                            for ch in 0..4 {
                                sum[ch] += src[si + ch] as u32;
                            }
                            count += 1;
                        }
                    }
                }
                if count > 0 {
                    for ch in 0..4 {
                        out[idx + ch] = (sum[ch] / count) as u8;
                    }
                }
            }
        }
    }
    pixels.copy_from_slice(&out);
}

/// Sharpen: unsharp mask. amount 0..1 controls intensity.
fn apply_sharpen(pixels: &mut [u8], amount: f32, w: usize, h: usize) {
    if amount < 0.01 {
        return;
    }
    let orig = pixels.to_vec();
    // First blur the original
    let mut blurred = orig.clone();
    let sigma = 1.5f32;
    let radius = (sigma * 3.0f32).ceil() as usize;
    blur_pass(&mut blurred, &None, radius, w, h, true);
    blur_pass(&mut blurred, &None, radius, w, h, false);

    for i in (0..w * h * 4).step_by(4) {
        if orig[i + 3] == 0 {
            continue;
        }
        for ch in 0..3 {
            let orig_val = orig[i + ch] as f32;
            let blur_val = blurred[i + ch] as f32;
            let sharp = orig_val + (orig_val - blur_val) * amount;
            pixels[i + ch] = sharp.clamp(0.0, 255.0) as u8;
        }
    }
}

/// Vignette: darken edges. strength 0..1.
fn apply_vignette(pixels: &mut [u8], strength: f32, w: usize, h: usize) {
    if strength < 0.01 {
        return;
    }
    let cx = w as f32 / 2.0;
    let cy = h as f32 / 2.0;
    let max_r = (cx * cx + cy * cy).sqrt();
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            if pixels[idx + 3] == 0 {
                continue;
            }
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt() / max_r;
            let vignette = 1.0 - (dist * strength).min(1.0);
            for ch in 0..3 {
                pixels[idx + ch] = (pixels[idx + ch] as f32 * vignette).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Film grain: random noise overlay. amount 0..1.
fn apply_film_grain(pixels: &mut [u8], amount: f32, w: usize, h: usize) {
    if amount < 0.001 {
        return;
    }
    // Simple deterministic pseudo-random per pixel
    let mut seed: u32 = 0xDEADBEEF;
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        let noise = ((seed >> 16) as f32 / 65535.0 - 0.5) * 2.0 * amount * 255.0;
        for ch in 0..3 {
            let val = pixels[i + ch] as f32 + noise;
            pixels[i + ch] = val.clamp(0.0, 255.0) as u8;
        }
    }
}

/// Chroma key: key out a specific hue range. key_hue 0..360, tolerance degrees.
fn apply_chroma_key(pixels: &mut [u8], key_hue: f32, tolerance: f32, w: usize, h: usize) {
    let half_tol = tolerance / 2.0;
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        let r = pixels[i] as f32 / 255.0;
        let g = pixels[i + 1] as f32 / 255.0;
        let b = pixels[i + 2] as f32 / 255.0;
        let (h, _, _) = rgb_to_hsl(r, g, b);
        let hue_deg = h * 360.0;
        // Check if hue is within tolerance of key_hue
        let hue_diff = (hue_deg - key_hue).abs();
        let hue_diff = hue_diff.min(360.0 - hue_diff);
        if hue_diff < half_tol {
            // Feather alpha based on distance to tolerance edge
            let alpha = ((hue_diff / half_tol).clamp(0.0, 1.0)) as u8;
            pixels[i + 3] = (pixels[i + 3] as f32 * alpha as f32 / 255.0) as u8;
            // Also desaturate in the key region
            if hue_diff < half_tol * 0.5 {
                let gray = (0.299 * r + 0.587 * g + 0.114 * b) * 255.0;
                pixels[i] = gray as u8;
                pixels[i + 1] = gray as u8;
                pixels[i + 2] = gray as u8;
            }
        }
    }
}

/// Glow: brightness-thresholded copy, box-blurred, added back on top.
/// Three box-blur passes approximate a gaussian.
fn apply_glow(pixels: &mut [u8], radius: f32, intensity: f32, w: usize, h: usize) {
    if radius < 0.5 || intensity <= 0.0 || w == 0 || h == 0 {
        return;
    }
    // Extract bright regions (luma > 0.6) into a working buffer
    let mut glow: Vec<f32> = vec![0.0; w * h * 3];
    for (pi, gi) in (0..w * h * 4).step_by(4).zip((0..w * h * 3).step_by(3)) {
        let r = pixels[pi] as f32 / 255.0;
        let g = pixels[pi + 1] as f32 / 255.0;
        let b = pixels[pi + 2] as f32 / 255.0;
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;
        if luma > 0.6 {
            let k = (luma - 0.6) / 0.4; // ramp 0..1
            glow[gi] = r * k;
            glow[gi + 1] = g * k;
            glow[gi + 2] = b * k;
        }
    }
    // Separable box blur, 2 passes for a smooth falloff
    let rad = (radius as usize).clamp(1, w.min(h) / 2);
    let mut tmp = vec![0.0f32; w * h * 3];
    for _ in 0..2 {
        // Horizontal
        for y in 0..h {
            for c in 0..3 {
                let mut acc = 0.0f32;
                let norm = (2 * rad + 1) as f32;
                for x in 0..(rad.min(w)) {
                    acc += glow[(y * w + x) * 3 + c];
                }
                acc += glow[(y * w) * 3 + c] * (rad + 1) as f32; // edge clamp
                for x in 0..w {
                    let add_x = (x + rad).min(w - 1);
                    let sub_x = x.saturating_sub(rad + 1);
                    acc += glow[(y * w + add_x) * 3 + c];
                    if x > rad {
                        acc -= glow[(y * w + sub_x) * 3 + c];
                    } else {
                        acc -= glow[(y * w) * 3 + c];
                    }
                    tmp[(y * w + x) * 3 + c] = acc / norm;
                }
            }
        }
        // Vertical
        for x in 0..w {
            for c in 0..3 {
                let mut acc = 0.0f32;
                let norm = (2 * rad + 1) as f32;
                for y in 0..(rad.min(h)) {
                    acc += tmp[(y * w + x) * 3 + c];
                }
                acc += tmp[x * 3 + c] * (rad + 1) as f32;
                for y in 0..h {
                    let add_y = (y + rad).min(h - 1);
                    let sub_y = y.saturating_sub(rad + 1);
                    acc += tmp[(add_y * w + x) * 3 + c];
                    if y > rad {
                        acc -= tmp[(sub_y * w + x) * 3 + c];
                    } else {
                        acc -= tmp[x * 3 + c];
                    }
                    glow[(y * w + x) * 3 + c] = acc / norm;
                }
            }
        }
    }
    // Additive blend back
    for (pi, gi) in (0..w * h * 4).step_by(4).zip((0..w * h * 3).step_by(3)) {
        if pixels[pi + 3] == 0 {
            continue;
        }
        for c in 0..3 {
            let v = pixels[pi + c] as f32 + glow[gi + c] * intensity * 255.0;
            pixels[pi + c] = v.clamp(0.0, 255.0) as u8;
        }
    }
}

/// Luma key: pixels darker than `threshold` become transparent, with a
/// `tolerance`-wide soft edge around the threshold.
fn apply_luma_key(pixels: &mut [u8], threshold: f32, tolerance: f32, w: usize, h: usize) {
    let lo = threshold - tolerance;
    let hi = threshold + tolerance;
    let range = (hi - lo).max(1e-6);
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        let luma = (0.299 * pixels[i] as f32
            + 0.587 * pixels[i + 1] as f32
            + 0.114 * pixels[i + 2] as f32)
            / 255.0;
        let k = ((luma - lo) / range).clamp(0.0, 1.0);
        // Smoothstep for a soft edge
        let k = k * k * (3.0 - 2.0 * k);
        pixels[i + 3] = (pixels[i + 3] as f32 * k) as u8;
    }
}

/// Lens distortion: radial remap r' = r·(1 + k1·r² + k2·r⁴), bilinear sampled.
/// k1 > 0 barrel, k1 < 0 pincushion; k2 is the quartic term.
fn apply_distort(pixels: &mut [u8], k1: f32, k2: f32, w: usize, h: usize) {
    if (k1 == 0.0 && k2 == 0.0) || w < 2 || h < 2 {
        return;
    }
    let src = pixels.to_vec();
    let cx = (w as f32 - 1.0) / 2.0;
    let cy = (h as f32 - 1.0) / 2.0;
    let max_r = (cx * cx + cy * cy).sqrt().max(1e-6);
    for y in 0..h {
        for x in 0..w {
            let nx = (x as f32 - cx) / max_r;
            let ny = (y as f32 - cy) / max_r;
            let r2 = nx * nx + ny * ny;
            let scale = 1.0 + k1 * r2 + k2 * r2 * r2;
            let sx = cx + nx * scale * max_r;
            let sy = cy + ny * scale * max_r;
            let di = (y * w + x) * 4;
            if sx < 0.0 || sy < 0.0 || sx > (w - 1) as f32 || sy > (h - 1) as f32 {
                pixels[di + 3] = 0; // outside source — transparent
                continue;
            }
            // Bilinear sample
            let x0 = sx as usize;
            let y0 = sy as usize;
            let x1 = (x0 + 1).min(w - 1);
            let y1 = (y0 + 1).min(h - 1);
            let fx = sx - x0 as f32;
            let fy = sy - y0 as f32;
            for c in 0..4 {
                let p00 = src[(y0 * w + x0) * 4 + c] as f32;
                let p10 = src[(y0 * w + x1) * 4 + c] as f32;
                let p01 = src[(y1 * w + x0) * 4 + c] as f32;
                let p11 = src[(y1 * w + x1) * 4 + c] as f32;
                let v = p00 * (1.0 - fx) * (1.0 - fy)
                    + p10 * fx * (1.0 - fy)
                    + p01 * (1.0 - fx) * fy
                    + p11 * fx * fy;
                pixels[di + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Additive noise. `seed` varies per frame so noise animates during playback.
fn apply_noise(pixels: &mut [u8], amount: f32, monochrome: bool, seed: u32, w: usize, h: usize) {
    if amount <= 0.0 {
        return;
    }
    // Cheap deterministic per-pixel hash (PCG-style mix)
    let hash = |x: u32| -> u32 {
        let mut v = x.wrapping_mul(747796405).wrapping_add(2891336453);
        v ^= v >> 17;
        v = v.wrapping_mul(0xed5ad4bb);
        v ^= v >> 11;
        v
    };
    let scale = amount * 255.0;
    for (idx, i) in (0..w * h * 4).step_by(4).enumerate() {
        if pixels[i + 3] == 0 {
            continue;
        }
        let base = hash(idx as u32 ^ seed.wrapping_mul(0x9e3779b9));
        if monochrome {
            let n = ((base & 0xffff) as f32 / 65535.0 - 0.5) * 2.0 * scale;
            for c in 0..3 {
                pixels[i + c] = (pixels[i + c] as f32 + n).clamp(0.0, 255.0) as u8;
            }
        } else {
            for c in 0..3 {
                let bits = (base >> (c * 10)) & 0x3ff;
                let n = (bits as f32 / 1023.0 - 0.5) * 2.0 * scale;
                pixels[i + c] = (pixels[i + c] as f32 + n).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Build a 256-entry lookup table from curve control points
/// (piecewise-linear interpolation; points are [x, y] in 0..255).
fn curve_to_lut(flat: &[f32]) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let pts: Vec<[f32; 2]> = flat.chunks_exact(2).map(|c| [c[0], c[1]]).collect();
    if pts.len() < 2 {
        for (i, v) in lut.iter_mut().enumerate() {
            *v = i as u8; // identity
        }
        return lut;
    }
    for (i, v) in lut.iter_mut().enumerate() {
        let x = i as f32;
        let y = if x <= pts[0][0] {
            pts[0][1]
        } else if x >= pts[pts.len() - 1][0] {
            pts[pts.len() - 1][1]
        } else {
            let mut out = pts[pts.len() - 1][1];
            for seg in pts.windows(2) {
                if x >= seg[0][0] && x <= seg[1][0] {
                    let span = (seg[1][0] - seg[0][0]).max(1e-6);
                    let t = (x - seg[0][0]) / span;
                    out = seg[0][1] + (seg[1][1] - seg[0][1]) * t;
                    break;
                }
            }
            out
        };
        *v = y.round().clamp(0.0, 255.0) as u8;
    }
    lut
}

/// Color curves: per-channel LUTs, then the master curve on all channels.
fn apply_color_curves(pixels: &mut [u8], pass: &EffectPassDescriptor, w: usize, h: usize) {
    let lut_m = curve_to_lut(&get_uniform_vec(pass, "curve_master"));
    let lut_r = curve_to_lut(&get_uniform_vec(pass, "curve_r"));
    let lut_g = curve_to_lut(&get_uniform_vec(pass, "curve_g"));
    let lut_b = curve_to_lut(&get_uniform_vec(pass, "curve_b"));
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        pixels[i] = lut_m[lut_r[pixels[i] as usize] as usize];
        pixels[i + 1] = lut_m[lut_g[pixels[i + 1] as usize] as usize];
        pixels[i + 2] = lut_m[lut_b[pixels[i + 2] as usize] as usize];
    }
}

/// Color wheels (lift/gamma/gain style): hue+sat give a color shift direction,
/// bright lifts/lowers; each weighted by a shadows/midtones/highlights mask.
fn apply_color_wheels(pixels: &mut [u8], pass: &EffectPassDescriptor, w: usize, h: usize) {
    let v = get_uniform_vec(pass, "wheels");
    if v.len() < 9 {
        return;
    }
    // Per-range RGB offsets from (hue, sat): direction on the color wheel
    let mut offsets = [[0.0f32; 3]; 3]; // [shadow, mid, high][r,g,b]
    let mut brights = [0.0f32; 3];
    for range in 0..3 {
        let hue = v[range * 3];
        let sat = v[range * 3 + 1];
        brights[range] = v[range * 3 + 2];
        if sat > 0.0 {
            let (r, g, b) = hue_to_rgb_dir(hue);
            offsets[range] = [
                (r - 0.5) * 2.0 * sat,
                (g - 0.5) * 2.0 * sat,
                (b - 0.5) * 2.0 * sat,
            ];
        }
    }
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        let luma = (0.299 * pixels[i] as f32
            + 0.587 * pixels[i + 1] as f32
            + 0.114 * pixels[i + 2] as f32)
            / 255.0;
        // Tonal range weights, summing to ~1
        let w_shadow = (1.0 - luma) * (1.0 - luma);
        let w_high = luma * luma;
        let w_mid = (1.0 - w_shadow - w_high).max(0.0);
        let weights = [w_shadow, w_mid, w_high];
        for c in 0..3 {
            let mut val = pixels[i + c] as f32;
            for range in 0..3 {
                val += (offsets[range][c] * 0.5 + brights[range] * 0.5) * weights[range] * 255.0;
            }
            pixels[i + c] = val.clamp(0.0, 255.0) as u8;
        }
    }
}

/// RGB direction for a hue in 0..1 (full-saturation, mid-lightness HSL).
fn hue_to_rgb_dir(hue: f32) -> (f32, f32, f32) {
    let h = hue.rem_euclid(1.0);
    let hue_to_c = |t: f32| -> f32 {
        let t = t.rem_euclid(1.0);
        if t < 1.0 / 6.0 {
            t * 6.0
        } else if t < 0.5 {
            1.0
        } else if t < 2.0 / 3.0 {
            (2.0 / 3.0 - t) * 6.0
        } else {
            0.0
        }
    };
    (
        hue_to_c(h + 1.0 / 3.0),
        hue_to_c(h),
        hue_to_c(h - 1.0 / 3.0),
    )
}

/// Draw horizontally centered text onto an RGBA buffer with a 1px black
/// outline. `anchor_y` is the vertical center of the text as a 0..1 fraction
/// of the buffer height.
pub(crate) fn draw_text_on_rgba(
    pixels: &mut [u8],
    text: &str,
    font_size: f32,
    anchor_y: f32,
    color: [u8; 3],
    w: usize,
    h: usize,
) {
    use ab_glyph::{Font, ScaleFont};
    let Some(font) = super::preview::title_font() else {
        return;
    };
    if text.is_empty() || w == 0 || h == 0 {
        return;
    }
    let px = font_size.clamp(6.0, h as f32 * 0.9);
    let scaled = font.as_scaled(ab_glyph::PxScale::from(px));

    let mut width = 0.0f32;
    let mut prev: Option<ab_glyph::GlyphId> = None;
    for c in text.chars() {
        let id = scaled.glyph_id(c);
        if let Some(p) = prev {
            width += scaled.kern(p, id);
        }
        width += scaled.h_advance(id);
        prev = Some(id);
    }

    let line_h = scaled.ascent() - scaled.descent();
    let baseline_y = (h as f32 * anchor_y - line_h / 2.0 + scaled.ascent())
        .clamp(scaled.ascent(), h as f32);
    let mut caret_x = ((w as f32 - width) / 2.0).max(0.0);

    // Rasterize coverage mask + bbox
    let mut mask = vec![0.0f32; w * h];
    let (mut bx0, mut by0, mut bx1, mut by1) = (w as i32, h as i32, -1i32, -1i32);
    let mut prev: Option<ab_glyph::GlyphId> = None;
    for c in text.chars() {
        let id = scaled.glyph_id(c);
        if let Some(p) = prev {
            caret_x += scaled.kern(p, id);
        }
        let glyph = id.with_scale_and_position(
            ab_glyph::PxScale::from(px),
            ab_glyph::point(caret_x, baseline_y),
        );
        caret_x += scaled.h_advance(id);
        prev = Some(id);
        if let Some(og) = font.outline_glyph(glyph) {
            let bounds = og.px_bounds();
            og.draw(|gx, gy, cov| {
                let x = bounds.min.x as i32 + gx as i32;
                let y = bounds.min.y as i32 + gy as i32;
                if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h && cov > 0.0 {
                    mask[y as usize * w + x as usize] = cov;
                    bx0 = bx0.min(x);
                    by0 = by0.min(y);
                    bx1 = bx1.max(x);
                    by1 = by1.max(y);
                }
            });
        }
    }
    if bx1 < 0 {
        return;
    }

    // Composite: black outline (1px dilation) then fill
    let y0 = (by0 - 1).max(0);
    let y1 = (by1 + 1).min(h as i32 - 1);
    let x0 = (bx0 - 1).max(0);
    let x1 = (bx1 + 1).min(w as i32 - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let mut outline = 0.0f32;
            for oy in -1i32..=1 {
                for ox in -1i32..=1 {
                    let nx = x + ox;
                    let ny = y + oy;
                    if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                        outline = outline.max(mask[ny as usize * w + nx as usize]);
                    }
                }
            }
            if outline <= 0.0 {
                continue;
            }
            let fill = mask[y as usize * w + x as usize];
            let idx = (y as usize * w + x as usize) * 4;
            // Blend outline (black) then fill (color) over the existing pixel
            let out_a = outline * 0.9;
            for c in 0..3 {
                let mut v = pixels[idx + c] as f32 * (1.0 - out_a);
                v = v * (1.0 - fill) + color[c] as f32 * fill;
                pixels[idx + c] = v.clamp(0.0, 255.0) as u8;
            }
            let a = pixels[idx + 3] as f32 / 255.0;
            let new_a = a + (1.0 - a) * outline.max(fill);
            pixels[idx + 3] = (new_a * 255.0) as u8;
        }
    }
}

// ── 3D LUT (.cube) support ─────────────────────────────────────────────────

/// Parsed 3D LUT. Data is indexed `r + size·g + size²·b` (red fastest —
/// the .cube standard ordering), values in 0..1.
struct Lut3d {
    size: usize,
    data: Vec<[f32; 3]>,
    domain_min: [f32; 3],
    domain_max: [f32; 3],
}

/// Parse a .cube file. Returns None on any structural error.
fn parse_cube_lut(text: &str) -> Option<Lut3d> {
    let mut size = 0usize;
    let mut domain_min = [0.0f32; 3];
    let mut domain_max = [1.0f32; 3];
    let mut data: Vec<[f32; 3]> = Vec::new();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let first = parts.next()?;
        match first {
            "TITLE" | "LUT_1D_SIZE" => continue, // 1D LUTs unsupported — skip
            "LUT_3D_SIZE" => {
                size = parts.next()?.parse().ok()?;
                data.reserve(size * size * size);
            }
            "DOMAIN_MIN" => {
                for v in domain_min.iter_mut() {
                    *v = parts.next()?.parse().ok()?;
                }
            }
            "DOMAIN_MAX" => {
                for v in domain_max.iter_mut() {
                    *v = parts.next()?.parse().ok()?;
                }
            }
            _ => {
                // Data row: three floats
                let r: f32 = first.parse().ok()?;
                let g: f32 = parts.next()?.parse().ok()?;
                let b: f32 = parts.next()?.parse().ok()?;
                data.push([r, g, b]);
            }
        }
    }

    if size < 2 || data.len() != size * size * size {
        return None;
    }
    Some(Lut3d {
        size,
        data,
        domain_min,
        domain_max,
    })
}

/// Global LUT cache keyed by file path. Failures are cached too so a broken
/// file isn't re-read every frame.
fn lut_cache(path: &str) -> Option<std::sync::Arc<Lut3d>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Arc<Lut3d>>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cache.lock().ok()?;
    if let Some(cached) = map.get(path) {
        return cached.clone();
    }
    let parsed = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_cube_lut(&text))
        .map(Arc::new);
    if parsed.is_none() {
        tracing::warn!("[lut3d] failed to load LUT: {path}");
    }
    map.insert(path.to_string(), parsed.clone());
    parsed
}

/// Trilinear sample of the LUT at an RGB point in 0..1.
fn lut_sample(lut: &Lut3d, r: f32, g: f32, b: f32) -> [f32; 3] {
    let n = lut.size;
    let map = |v: f32, c: usize| -> f32 {
        let lo = lut.domain_min[c];
        let hi = lut.domain_max[c];
        (((v - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0)) * (n - 1) as f32
    };
    let (fr, fg, fb) = (map(r, 0), map(g, 1), map(b, 2));
    let (r0, g0, b0) = (fr as usize, fg as usize, fb as usize);
    let (r1, g1, b1) = (
        (r0 + 1).min(n - 1),
        (g0 + 1).min(n - 1),
        (b0 + 1).min(n - 1),
    );
    let (tr, tg, tb) = (fr - r0 as f32, fg - g0 as f32, fb - b0 as f32);
    let at = |ri: usize, gi: usize, bi: usize| -> [f32; 3] {
        lut.data[ri + n * gi + n * n * bi]
    };
    let mut out = [0.0f32; 3];
    for c in 0..3 {
        let c00 = at(r0, g0, b0)[c] * (1.0 - tr) + at(r1, g0, b0)[c] * tr;
        let c10 = at(r0, g1, b0)[c] * (1.0 - tr) + at(r1, g1, b0)[c] * tr;
        let c01 = at(r0, g0, b1)[c] * (1.0 - tr) + at(r1, g0, b1)[c] * tr;
        let c11 = at(r0, g1, b1)[c] * (1.0 - tr) + at(r1, g1, b1)[c] * tr;
        let c0 = c00 * (1.0 - tg) + c10 * tg;
        let c1 = c01 * (1.0 - tg) + c11 * tg;
        out[c] = c0 * (1.0 - tb) + c1 * tb;
    }
    out
}

/// Apply a 3D LUT loaded from `path` (cached) to the pixel buffer.
fn apply_lut3d(pixels: &mut [u8], path: &str, w: usize, h: usize) {
    let Some(lut) = lut_cache(path) else {
        return;
    };
    for i in (0..w * h * 4).step_by(4) {
        if pixels[i + 3] == 0 {
            continue;
        }
        let out = lut_sample(
            &lut,
            pixels[i] as f32 / 255.0,
            pixels[i + 1] as f32 / 255.0,
            pixels[i + 2] as f32 / 255.0,
        );
        for c in 0..3 {
            pixels[i + c] = (out[c] * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod effect_tests {
    use super::*;

    fn pass(shader: &str, uniforms: &[(&str, EffectUniformValueDescriptor)]) -> EffectPassDescriptor {
        EffectPassDescriptor {
            shader: shader.into(),
            uniforms: uniforms
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        }
    }

    fn gray_frame(w: usize, h: usize, v: u8) -> Vec<u8> {
        let mut px = vec![v; w * h * 4];
        for i in (0..w * h * 4).step_by(4) {
            px[i + 3] = 255;
        }
        px
    }

    #[test]
    fn luma_key_keys_out_dark() {
        let (w, h) = (8, 8);
        let mut dark = gray_frame(w, h, 20);
        let mut bright = gray_frame(w, h, 230);
        let p = pass(
            "luma-key",
            &[
                ("threshold", EffectUniformValueDescriptor::Number(0.5)),
                ("tolerance", EffectUniformValueDescriptor::Number(0.1)),
            ],
        );
        apply_effect_cpu(&mut dark, &p, w, h);
        apply_effect_cpu(&mut bright, &p, w, h);
        assert_eq!(dark[3], 0, "dark pixel should be transparent");
        assert_eq!(bright[3], 255, "bright pixel should be opaque");
    }

    #[test]
    fn noise_changes_pixels_and_is_deterministic() {
        let (w, h) = (16, 16);
        let base = gray_frame(w, h, 128);
        let p = pass(
            "noise",
            &[
                ("amount", EffectUniformValueDescriptor::Number(0.3)),
                ("monochrome", EffectUniformValueDescriptor::Number(0.0)),
                ("seed", EffectUniformValueDescriptor::Number(7.0)),
            ],
        );
        let mut a = base.clone();
        let mut b = base.clone();
        apply_effect_cpu(&mut a, &p, w, h);
        apply_effect_cpu(&mut b, &p, w, h);
        assert_ne!(a, base, "noise should perturb pixels");
        assert_eq!(a, b, "same seed must give same noise");
    }

    #[test]
    fn curves_lut_inverts() {
        // Inverted master curve: (0,255) → (255,0)
        let flat = vec![0.0f32, 255.0, 255.0, 0.0];
        let lut = curve_to_lut(&flat);
        assert_eq!(lut[0], 255);
        assert_eq!(lut[255], 0);
        assert!((lut[128] as i32 - 127).abs() <= 1);
    }

    #[test]
    fn distort_keeps_center_and_clears_corners() {
        let (w, h) = (32, 32);
        let mut px = gray_frame(w, h, 200);
        let p = pass(
            "distort",
            &[
                ("k1", EffectUniformValueDescriptor::Number(0.8)),
                ("k2", EffectUniformValueDescriptor::Number(0.0)),
            ],
        );
        apply_effect_cpu(&mut px, &p, w, h);
        let center = ((h / 2) * w + w / 2) * 4;
        assert_eq!(px[center + 3], 255, "center should stay opaque");
        assert_eq!(px[3], 0, "barrel-distorted corner samples outside source");
    }

    #[test]
    fn glow_brightens_bright_regions() {
        let (w, h) = (24, 24);
        let mut px = gray_frame(w, h, 0);
        // Bright square in the middle
        for y in 10..14 {
            for x in 10..14 {
                let i = (y * w + x) * 4;
                px[i] = 255;
                px[i + 1] = 255;
                px[i + 2] = 255;
            }
        }
        let before = px.clone();
        let p = pass(
            "glow",
            &[
                ("radius", EffectUniformValueDescriptor::Number(4.0)),
                ("intensity", EffectUniformValueDescriptor::Number(2.0)),
            ],
        );
        apply_effect_cpu(&mut px, &p, w, h);
        // A pixel near (but outside) the bright square should now be brighter
        let near = ((8usize) * w + 12) * 4;
        assert!(
            px[near] > before[near],
            "glow should spill into neighbors: {} vs {}",
            px[near],
            before[near]
        );
    }

    #[test]
    fn timecode_draws_text() {
        let (w, h) = (160, 90);
        let mut px = gray_frame(w, h, 0);
        let p = pass(
            "timecode",
            &[
                ("font_size", EffectUniformValueDescriptor::Number(16.0)),
                ("position", EffectUniformValueDescriptor::Number(1.0)),
                ("frame", EffectUniformValueDescriptor::Number(90.0)),
                ("fps", EffectUniformValueDescriptor::Number(30.0)),
            ],
        );
        apply_effect_cpu(&mut px, &p, w, h);
        let lit = px.chunks_exact(4).filter(|c| c[0] > 128).count();
        assert!(lit > 20, "timecode text should draw white pixels, got {lit}");
    }

    #[test]
    fn cube_lut_parses_and_inverts() {
        // 2-point inversion LUT: output = 1 - input
        let cube = "\
# comment
TITLE \"invert\"
LUT_3D_SIZE 2
1.0 1.0 1.0
0.0 1.0 1.0
1.0 0.0 1.0
0.0 0.0 1.0
1.0 1.0 0.0
0.0 1.0 0.0
1.0 0.0 0.0
0.0 0.0 0.0
";
        let lut = parse_cube_lut(cube).expect("parse");
        assert_eq!(lut.size, 2);
        let black = lut_sample(&lut, 0.0, 0.0, 0.0);
        let white = lut_sample(&lut, 1.0, 1.0, 1.0);
        let mid = lut_sample(&lut, 0.5, 0.5, 0.5);
        assert!((black[0] - 1.0).abs() < 1e-5, "black → white");
        assert!((white[0]).abs() < 1e-5, "white → black");
        assert!((mid[0] - 0.5).abs() < 1e-5, "mid stays mid (trilinear)");
    }

    #[test]
    fn cube_lut_rejects_truncated() {
        assert!(parse_cube_lut("LUT_3D_SIZE 2\n1.0 1.0 1.0\n").is_none());
    }

    #[test]
    fn color_wheels_warm_shadows() {
        let (w, h) = (8, 8);
        let mut px = gray_frame(w, h, 40); // dark gray → shadows
        // Push shadows toward red (hue 0), full sat
        let p = pass(
            "color-wheels",
            &[(
                "wheels",
                EffectUniformValueDescriptor::Vector(vec![
                    0.0, 1.0, 0.0, // shadows: red
                    0.0, 0.0, 0.0, // mids neutral
                    0.0, 0.0, 0.0, // highs neutral
                ]),
            )],
        );
        apply_effect_cpu(&mut px, &p, w, h);
        assert!(px[0] > px[2], "red channel should exceed blue: r={} b={}", px[0], px[2]);
    }
}
