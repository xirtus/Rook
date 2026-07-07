//! WGSL per-layer effect execution.
//!
//! Runs a layer's `effect_pass_groups` as GPU render passes inside the
//! compositor, after the quad transform — so spatial effects operate at
//! canvas resolution and no CPU pixel work remains for supported shaders.
//!
//! Every effect shares one bind layout: source texture + sampler + a
//! 4×vec4 uniform block. `pack_uniforms` maps each shader's named
//! uniforms (the same names `effect_to_pass` emits and the CPU path
//! consumes) into the fixed slots its WGSL body reads.
//!
//! The CPU implementations operate on stored (sRGB-encoded) bytes. When
//! the compositor's render targets are an `*Srgb` format, sampling
//! returns linear values — so each shader converts to the byte domain,
//! applies the same math as the CPU path, and converts back (`v3.w`
//! carries the "is sRGB" flag). On non-sRGB targets the conversions are
//! skipped and the math runs on raw normalized bytes, matching the CPU
//! path exactly.
//!
//! Not GPU-ported (still CPU-side pre-upload): glow (multi-input
//! combine), color-curves (256-entry LUTs), color-wheels, lut3d (3D
//! texture), text-overlay and timecode (CPU text rasterization).

use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;

use crate::compositor::{EffectPassDescriptor, EffectUniformValueDescriptor};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct EffectUniformBuffer {
    v: [[f32; 4]; 4],
}

/// Single-input shaders with their own render pipeline.
pub const GPU_SHADERS: &[&str] = &[
    "brightness",
    "contrast",
    "saturation",
    "exposure",
    "hue-rotate",
    "color-balance",
    "vignette",
    "luma-key",
    "chroma-key",
    "distort",
    "film-grain",
    "noise",
    "sharpen",
    "gaussian-blur",
    "color-wheels",
];

/// Shaders with dedicated multi-texture or multi-pass routing in `apply`.
const GPU_COMPOSITE_SHADERS: &[&str] = &["glow", "color-curves", "lut3d"];

/// Internal sub-pass shaders (not addressable from pass descriptors).
const INTERNAL_SHADERS: &[&str] = &["glow-extract"];

pub fn is_gpu_shader(shader: &str) -> bool {
    GPU_SHADERS.contains(&shader) || GPU_COMPOSITE_SHADERS.contains(&shader)
}

/// Shared WGSL preamble: fullscreen triangle VS, bindings, helpers.
const PREAMBLE: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    // Fullscreen triangle: (-1,-1) (3,-1) (-1,3).
    let x = f32(i32(vi) / 2) * 4.0 - 1.0;
    let y = f32(i32(vi) % 2) * 4.0 - 1.0;
    var out: VsOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    // NDC +1 = framebuffer top = v 0 (matches the compositor passes).
    out.uv = vec2<f32>((x + 1.0) / 2.0, 1.0 - (y + 1.0) / 2.0);
    return out;
}

struct Params {
    v0: vec4<f32>,
    v1: vec4<f32>,
    v2: vec4<f32>,
    v3: vec4<f32>,
};

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;
@group(0) @binding(2) var<uniform> P: Params;

fn lin2srgb(c: vec3<f32>) -> vec3<f32> {
    let lo = c * 12.92;
    let hi = 1.055 * pow(max(c, vec3<f32>(0.0)), vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(hi, lo, c <= vec3<f32>(0.0031308));
}

fn srgb2lin(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

// Sample in the stored-byte domain (the domain CPU effects use).
fn load_rgba(uv: vec2<f32>) -> vec4<f32> {
    let s = textureSampleLevel(src_tex, src_samp, uv, 0.0);
    if (P.v3.w > 0.5) {
        return vec4<f32>(lin2srgb(s.rgb), s.a);
    }
    return s;
}

// Convert a byte-domain result back for the render target.
fn store_rgba(c: vec4<f32>) -> vec4<f32> {
    let rgb = clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    if (P.v3.w > 0.5) {
        return vec4<f32>(srgb2lin(rgb), c.a);
    }
    return vec4<f32>(rgb, c.a);
}

fn luma709(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.299, 0.587, 0.114));
}

fn rgb2hsl(c: vec3<f32>) -> vec3<f32> {
    let mx = max(c.r, max(c.g, c.b));
    let mn = min(c.r, min(c.g, c.b));
    let l = (mx + mn) / 2.0;
    let d = mx - mn;
    if (d < 1e-6) {
        return vec3<f32>(0.0, 0.0, l);
    }
    var s: f32;
    if (l > 0.5) {
        s = d / (2.0 - mx - mn);
    } else {
        s = d / (mx + mn);
    }
    var h: f32;
    if (mx == c.r) {
        h = (c.g - c.b) / d + select(0.0, 6.0, c.g < c.b);
    } else if (mx == c.g) {
        h = (c.b - c.r) / d + 2.0;
    } else {
        h = (c.r - c.g) / d + 4.0;
    }
    return vec3<f32>(h / 6.0, s, l);
}

fn hue2rgb(p: f32, q: f32, t0: f32) -> f32 {
    var t = t0;
    if (t < 0.0) { t = t + 1.0; }
    if (t > 1.0) { t = t - 1.0; }
    if (t < 1.0 / 6.0) { return p + (q - p) * 6.0 * t; }
    if (t < 1.0 / 2.0) { return q; }
    if (t < 2.0 / 3.0) { return p + (q - p) * (2.0 / 3.0 - t) * 6.0; }
    return p;
}

fn hsl2rgb(hsl: vec3<f32>) -> vec3<f32> {
    if (hsl.y < 1e-6) {
        return vec3<f32>(hsl.z);
    }
    var q: f32;
    if (hsl.z < 0.5) {
        q = hsl.z * (1.0 + hsl.y);
    } else {
        q = hsl.z + hsl.y - hsl.z * hsl.y;
    }
    let p = 2.0 * hsl.z - q;
    return vec3<f32>(
        hue2rgb(p, q, hsl.x + 1.0 / 3.0),
        hue2rgb(p, q, hsl.x),
        hue2rgb(p, q, hsl.x - 1.0 / 3.0),
    );
}

fn hash21(p: vec2<f32>) -> f32 {
    let h = dot(p, vec2<f32>(127.1, 311.7));
    return fract(sin(h) * 43758.5453123);
}
"#;

/// Fragment body per shader id. Uniform slot assignments documented in
/// `pack_uniforms`.
fn fragment_body(shader: &str) -> Option<&'static str> {
    Some(match shader {
        // v0.x = amount
        "brightness" => r#"
            var c = load_rgba(in.uv);
            return store_rgba(vec4<f32>(c.rgb + P.v0.x, c.a));
        "#,
        // v0.x = amount
        "contrast" => r#"
            var c = load_rgba(in.uv);
            let mid = 128.0 / 255.0;
            let rgb = (c.rgb - mid) * (1.0 + P.v0.x) + mid;
            return store_rgba(vec4<f32>(rgb, c.a));
        "#,
        // v0.x = amount
        "saturation" => r#"
            var c = load_rgba(in.uv);
            let gray = luma709(c.rgb);
            let rgb = gray + (c.rgb - gray) * (1.0 + P.v0.x);
            return store_rgba(vec4<f32>(rgb, c.a));
        "#,
        // v0.x = amount (stops)
        "exposure" => r#"
            var c = load_rgba(in.uv);
            return store_rgba(vec4<f32>(c.rgb * exp2(P.v0.x), c.a));
        "#,
        // v0.x = degrees
        "hue-rotate" => r#"
            var c = load_rgba(in.uv);
            var hsl = rgb2hsl(c.rgb);
            hsl.x = fract(hsl.x + P.v0.x / 360.0 + 1.0);
            return store_rgba(vec4<f32>(hsl2rgb(hsl), c.a));
        "#,
        // v0.xyz = r/g/b adjustments
        "color-balance" => r#"
            var c = load_rgba(in.uv);
            return store_rgba(vec4<f32>(c.rgb + P.v0.xyz, c.a));
        "#,
        // v0.x = strength, v1.xy = resolution
        "vignette" => r#"
            var c = load_rgba(in.uv);
            let half_res = P.v1.xy / 2.0;
            let d = length((in.uv - 0.5) * P.v1.xy) / max(length(half_res), 1e-6);
            let v = 1.0 - min(d * P.v0.x, 1.0);
            return store_rgba(vec4<f32>(c.rgb * v, c.a));
        "#,
        // v0.x = threshold, v0.y = tolerance
        "luma-key" => r#"
            var c = load_rgba(in.uv);
            let lo = P.v0.x - P.v0.y;
            let range = max(P.v0.y * 2.0, 1e-6);
            let k0 = clamp((luma709(c.rgb) - lo) / range, 0.0, 1.0);
            let k = k0 * k0 * (3.0 - 2.0 * k0);
            return store_rgba(vec4<f32>(c.rgb, c.a * k));
        "#,
        // v0.x = key hue (deg), v0.y = tolerance (deg)
        "chroma-key" => r#"
            var c = load_rgba(in.uv);
            let half_tol = max(P.v0.y / 2.0, 1e-6);
            let hue = rgb2hsl(c.rgb).x * 360.0;
            var diff = abs(hue - P.v0.x);
            diff = min(diff, 360.0 - diff);
            if (diff < half_tol) {
                let k = clamp(diff / half_tol, 0.0, 1.0);
                var rgb = c.rgb;
                if (diff < half_tol * 0.5) {
                    rgb = vec3<f32>(luma709(c.rgb));
                }
                return store_rgba(vec4<f32>(rgb, c.a * k));
            }
            return store_rgba(c);
        "#,
        // v0.x = k1, v0.y = k2, v1.xy = resolution
        "distort" => r#"
            let half_res = P.v1.xy / 2.0;
            let max_r = max(length(half_res), 1e-6);
            let n = (in.uv - 0.5) * P.v1.xy / max_r;
            let r2 = dot(n, n);
            let scale = 1.0 + P.v0.x * r2 + P.v0.y * r2 * r2;
            let suv = 0.5 + n * scale * max_r / P.v1.xy;
            if (suv.x < 0.0 || suv.y < 0.0 || suv.x > 1.0 || suv.y > 1.0) {
                return vec4<f32>(0.0);
            }
            return store_rgba(load_rgba(suv));
        "#,
        // v0.x = amount, v0.y = seed, v1.xy = resolution
        "film-grain" => r#"
            var c = load_rgba(in.uv);
            let n = (hash21(in.uv * P.v1.xy + P.v0.y) - 0.5) * 2.0 * P.v0.x;
            return store_rgba(vec4<f32>(c.rgb + n, c.a));
        "#,
        // v0.x = amount, v0.y = monochrome flag, v0.z = seed, v1.xy = resolution
        "noise" => r#"
            var c = load_rgba(in.uv);
            let p = in.uv * P.v1.xy + P.v0.z;
            var n: vec3<f32>;
            if (P.v0.y > 0.5) {
                n = vec3<f32>((hash21(p) - 0.5) * 2.0);
            } else {
                n = vec3<f32>(
                    hash21(p) - 0.5,
                    hash21(p + 17.0) - 0.5,
                    hash21(p + 43.0) - 0.5,
                ) * 2.0;
            }
            return store_rgba(vec4<f32>(c.rgb + n * P.v0.x, c.a));
        "#,
        // v0.x = amount, v1.xy = resolution. 3×3 unsharp mask (cheaper than
        // the CPU path's wide-radius unsharp; visually equivalent intent).
        "sharpen" => r#"
            let texel = 1.0 / P.v1.xy;
            var c = load_rgba(in.uv);
            let n = load_rgba(in.uv + vec2<f32>(0.0, -texel.y)).rgb
                  + load_rgba(in.uv + vec2<f32>(0.0, texel.y)).rgb
                  + load_rgba(in.uv + vec2<f32>(-texel.x, 0.0)).rgb
                  + load_rgba(in.uv + vec2<f32>(texel.x, 0.0)).rgb;
            let rgb = c.rgb + (c.rgb * 4.0 - n) * P.v0.x;
            return store_rgba(vec4<f32>(rgb, c.a));
        "#,
        // v0.x = sigma, v0.zw = direction, v1.xy = resolution.
        // True separable Gaussian (the CPU path approximates with a box).
        "gaussian-blur" => r#"
            let sigma = max(P.v0.x, 0.1);
            let radius = min(i32(ceil(sigma * 3.0)), 64);
            let texel = P.v0.zw / P.v1.xy;
            var sum = vec4<f32>(0.0);
            var wsum = 0.0;
            for (var k = -radius; k <= radius; k = k + 1) {
                let x = f32(k);
                let wgt = exp(-(x * x) / (2.0 * sigma * sigma));
                sum = sum + load_rgba(in.uv + texel * x) * wgt;
                wsum = wsum + wgt;
            }
            return store_rgba(sum / max(wsum, 1e-6));
        "#,
        // v0 = [shadow_hue, shadow_sat, shadow_bright, mid_hue],
        // v2 = [mid_sat, mid_bright, high_hue, high_sat], v3.x = high_bright.
        // Lift/gamma/gain wheels weighted by tonal-range masks.
        "color-wheels" => r#"
            var c = load_rgba(in.uv);
            let l = luma709(c.rgb);
            let w_shadow = (1.0 - l) * (1.0 - l);
            let w_high = l * l;
            let w_mid = max(1.0 - w_shadow - w_high, 0.0);
            let hues = vec3<f32>(P.v0.x, P.v0.w, P.v2.z);
            let sats = vec3<f32>(P.v0.y, P.v2.x, P.v2.w);
            let brights = vec3<f32>(P.v0.z, P.v2.y, P.v3.x);
            let weights = vec3<f32>(w_shadow, w_mid, w_high);
            var rgb = c.rgb;
            for (var range = 0; range < 3; range = range + 1) {
                var offset = vec3<f32>(0.0);
                if (sats[range] > 0.0) {
                    let dir = hsl2rgb(vec3<f32>(fract(hues[range] + 1.0), 1.0, 0.5));
                    offset = (dir - 0.5) * 2.0 * sats[range];
                }
                rgb = rgb + (offset * 0.5 + brights[range] * 0.5) * weights[range];
            }
            return store_rgba(vec4<f32>(rgb, c.a));
        "#,
        // Internal glow sub-pass: ramped bright-region extract (luma > 0.6).
        "glow-extract" => r#"
            let c = load_rgba(in.uv);
            let l = luma709(c.rgb);
            if (l > 0.6) {
                let k = (l - 0.6) / 0.4;
                return store_rgba(vec4<f32>(c.rgb * k, 1.0));
            }
            return store_rgba(vec4<f32>(0.0, 0.0, 0.0, 1.0));
        "#,
        _ => return None,
    })
}

/// Dual-input fragment bodies (`aux_tex` is the second texture).
fn dual_fragment_body(shader: &str) -> Option<&'static str> {
    Some(match shader {
        // v0.x = intensity. aux = blurred bright-region extract.
        "glow-combine" => r#"
            let c = load_rgba(in.uv);
            if (c.a == 0.0) {
                return store_rgba(c);
            }
            let g = textureSampleLevel(aux_tex, src_samp, in.uv, 0.0);
            var glow_rgb: vec3<f32>;
            if (P.v3.w > 0.5) {
                glow_rgb = lin2srgb(g.rgb);
            } else {
                glow_rgb = g.rgb;
            }
            return store_rgba(vec4<f32>(c.rgb + glow_rgb * P.v0.x, c.a));
        "#,
        // aux = 256×1 LUT texture: r/g/b channels hold the composed
        // (master ∘ channel) curves.
        "color-curves" => r#"
            let c = load_rgba(in.uv);
            let ri = i32(clamp(c.r, 0.0, 1.0) * 255.0 + 0.5);
            let gi = i32(clamp(c.g, 0.0, 1.0) * 255.0 + 0.5);
            let bi = i32(clamp(c.b, 0.0, 1.0) * 255.0 + 0.5);
            let rgb = vec3<f32>(
                textureLoad(aux_tex, vec2<i32>(ri, 0), 0).r,
                textureLoad(aux_tex, vec2<i32>(gi, 0), 0).g,
                textureLoad(aux_tex, vec2<i32>(bi, 0), 0).b,
            );
            return store_rgba(vec4<f32>(rgb, c.a));
        "#,
        _ => return None,
    })
}

/// 3D-LUT fragment body (`lut_tex` is a `texture_3d`).
/// v0.xyz = domain min, v2.xyz = domain max, v0.w = LUT size.
const LUT3D_FRAGMENT: &str = r#"
    let c = load_rgba(in.uv);
    let n = P.v0.w;
    let t = clamp((c.rgb - P.v0.xyz) / max(P.v2.xyz - P.v0.xyz, vec3<f32>(1e-6)),
                  vec3<f32>(0.0), vec3<f32>(1.0));
    // Sample at texel centers so hardware trilinear matches CPU trilinear.
    let coord = (t * (n - 1.0) + 0.5) / n;
    let rgb = textureSampleLevel(lut_tex, src_samp, coord, 0.0).rgb;
    return store_rgba(vec4<f32>(rgb, c.a));
"#;

fn uniform_f32(pass: &EffectPassDescriptor, key: &str, default: f32) -> f32 {
    pass.uniforms
        .get(key)
        .and_then(|v| match v {
            EffectUniformValueDescriptor::Number(n) => Some(*n),
            _ => None,
        })
        .unwrap_or(default)
}

fn uniform_vec2(pass: &EffectPassDescriptor, key: &str, default: [f32; 2]) -> [f32; 2] {
    pass.uniforms
        .get(key)
        .and_then(|v| match v {
            EffectUniformValueDescriptor::Vector(v) if v.len() >= 2 => Some([v[0], v[1]]),
            _ => None,
        })
        .unwrap_or(default)
}

/// Map a pass's named uniforms into the fixed 4×vec4 block for its
/// shader. `None` when the shader isn't GPU-supported. `v3.w` is the
/// "render target is sRGB" flag, set by the engine.
fn pack_uniforms(
    pass: &EffectPassDescriptor,
    width: u32,
    height: u32,
) -> Option<EffectUniformBuffer> {
    let mut v = [[0f32; 4]; 4];
    v[1][0] = width as f32;
    v[1][1] = height as f32;
    match pass.shader.as_str() {
        "brightness" | "contrast" | "saturation" | "exposure" => {
            v[0][0] = uniform_f32(pass, "amount", 0.0);
        }
        "hue-rotate" => v[0][0] = uniform_f32(pass, "degrees", 0.0),
        "color-balance" => {
            v[0][0] = uniform_f32(pass, "red", 0.0);
            v[0][1] = uniform_f32(pass, "green", 0.0);
            v[0][2] = uniform_f32(pass, "blue", 0.0);
        }
        "vignette" => v[0][0] = uniform_f32(pass, "strength", 0.5),
        "luma-key" => {
            v[0][0] = uniform_f32(pass, "threshold", 0.5);
            v[0][1] = uniform_f32(pass, "tolerance", 0.1);
        }
        "chroma-key" => {
            v[0][0] = uniform_f32(pass, "key_hue", 120.0);
            v[0][1] = uniform_f32(pass, "tolerance", 30.0);
        }
        "distort" => {
            v[0][0] = uniform_f32(pass, "k1", 0.0);
            v[0][1] = uniform_f32(pass, "k2", 0.0);
        }
        "film-grain" => {
            v[0][0] = uniform_f32(pass, "amount", 0.1);
            v[0][1] = uniform_f32(pass, "seed", 0.0);
        }
        "noise" => {
            v[0][0] = uniform_f32(pass, "amount", 0.05);
            v[0][1] = uniform_f32(pass, "monochrome", 0.0);
            v[0][2] = uniform_f32(pass, "seed", 0.0);
        }
        "sharpen" => v[0][0] = uniform_f32(pass, "amount", 0.5),
        "color-wheels" => {
            // [s_hue, s_sat, s_bright, m_hue, m_sat, m_bright, h_hue, h_sat, h_bright]
            let wheels = uniform_vec(pass, "wheels");
            if wheels.len() < 9 {
                // Same as the CPU path: malformed params are a no-op, but
                // the pass still counts as handled.
                return Some(EffectUniformBuffer { v });
            }
            v[0] = [wheels[0], wheels[1], wheels[2], wheels[3]];
            v[2] = [wheels[4], wheels[5], wheels[6], wheels[7]];
            v[3][0] = wheels[8];
        }
        "gaussian-blur" => {
            v[0][0] = uniform_f32(pass, "sigma", 5.0);
            let dir = uniform_vec2(pass, "direction", [1.0, 1.0]);
            v[0][2] = dir[0];
            v[0][3] = dir[1];
        }
        _ => return None,
    }
    Some(EffectUniformBuffer { v })
}

/// A parsed, GPU-resident 3D LUT.
struct GpuLut3d {
    texture: wgpu::Texture,
    size: u32,
    domain_min: [f32; 3],
    domain_max: [f32; 3],
}

/// GPU effect executor — one render pipeline per supported shader,
/// compiled once at compositor construction.
pub struct EffectsEngine {
    pipelines: HashMap<&'static str, wgpu::RenderPipeline>,
    dual_pipelines: HashMap<&'static str, wgpu::RenderPipeline>,
    lut3d_pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    dual_bind_group_layout: wgpu::BindGroupLayout,
    lut3d_bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    format: wgpu::TextureFormat,
    srgb: bool,
    /// 3D LUT cache by file path (failures cached as None).
    lut3d_cache: HashMap<String, Option<GpuLut3d>>,
}

fn texture_entry(binding: u32, dim: wgpu::TextureViewDimension) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            multisampled: false,
            view_dimension: dim,
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
        },
        count: None,
    }
}

fn sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

impl EffectsEngine {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let d2 = wgpu::TextureViewDimension::D2;
        let bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("effects-bgl"),
                entries: &[texture_entry(0, d2), sampler_entry(1), uniform_entry(2)],
            });
        let dual_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("effects-dual-bgl"),
                entries: &[
                    texture_entry(0, d2),
                    sampler_entry(1),
                    uniform_entry(2),
                    texture_entry(3, d2),
                ],
            });
        let lut3d_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("effects-lut3d-bgl"),
                entries: &[
                    texture_entry(0, d2),
                    sampler_entry(1),
                    uniform_entry(2),
                    texture_entry(3, wgpu::TextureViewDimension::D3),
                ],
            });

        let build_pipeline = |layout: &wgpu::BindGroupLayout,
                              name: &str,
                              extra_bindings: &str,
                              body: &str|
         -> wgpu::RenderPipeline {
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("effects-pipeline-layout"),
                bind_group_layouts: &[layout],
                push_constant_ranges: &[],
            });
            let source = format!(
                "{PREAMBLE}\n{extra_bindings}\n@fragment\nfn fs_main(in: VsOut) -> @location(0) vec4<f32> {{\n{body}\n}}\n"
            );
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(&format!("effect-{name}")),
                source: wgpu::ShaderSource::Wgsl(source.into()),
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(&format!("effect-pipeline-{name}")),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            })
        };

        let mut pipelines = HashMap::new();
        for &shader in GPU_SHADERS.iter().chain(INTERNAL_SHADERS) {
            if let Some(body) = fragment_body(shader) {
                pipelines.insert(shader, build_pipeline(&bind_group_layout, shader, "", body));
            }
        }
        let mut dual_pipelines = HashMap::new();
        for shader in ["glow-combine", "color-curves"] {
            let body = dual_fragment_body(shader).expect("dual shader body");
            dual_pipelines.insert(
                shader,
                build_pipeline(
                    &dual_bind_group_layout,
                    shader,
                    "@group(0) @binding(3) var aux_tex: texture_2d<f32>;",
                    body,
                ),
            );
        }
        let lut3d_pipeline = build_pipeline(
            &lut3d_bind_group_layout,
            "lut3d",
            "@group(0) @binding(3) var lut_tex: texture_3d<f32>;",
            LUT3D_FRAGMENT,
        );

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("effects-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            pipelines,
            dual_pipelines,
            lut3d_pipeline,
            bind_group_layout,
            dual_bind_group_layout,
            lut3d_bind_group_layout,
            sampler,
            format,
            srgb: format.is_srgb(),
            lut3d_cache: HashMap::new(),
        }
    }

    /// Render one effect pass from `src` into `dst`. `pool` is the
    /// compositor's render-target pool, used for multi-pass temporaries.
    /// Returns false when the shader isn't GPU-supported (caller leaves the
    /// pass to the CPU path).
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::Texture,
        dst: &wgpu::Texture,
        pass: &EffectPassDescriptor,
        width: u32,
        height: u32,
        pool: &mut Vec<wgpu::Texture>,
    ) -> bool {
        match pass.shader.as_str() {
            "glow" => self.apply_glow(device, encoder, src, dst, pass, width, height, pool),
            "color-curves" => {
                self.apply_color_curves(device, queue, encoder, src, dst, pass, width, height)
            }
            "lut3d" => self.apply_lut3d(device, queue, encoder, src, dst, pass, width, height),
            _ => {
                let Some(uniforms) = pack_uniforms(pass, width, height) else {
                    return false;
                };
                self.run_single(device, encoder, src, dst, &pass.shader, uniforms, width, height)
            }
        }
    }

    /// Execute one single-input pipeline by name.
    #[allow(clippy::too_many_arguments)]
    fn run_single(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::Texture,
        dst: &wgpu::Texture,
        shader: &str,
        mut uniforms: EffectUniformBuffer,
        _width: u32,
        _height: u32,
    ) -> bool {
        let Some(pipeline) = self.pipelines.get(shader) else {
            return false;
        };
        uniforms.v[3][3] = if self.srgb { 1.0 } else { 0.0 };
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("effect-uniforms"),
            contents: bytemuck::bytes_of(&uniforms),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let src_view = src.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("effect-bg"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: buffer.as_entire_binding(),
                },
            ],
        });
        self.draw(encoder, pipeline, &bind_group, dst);
        true
    }

    /// Execute a dual-input or LUT pipeline with an aux texture view.
    #[allow(clippy::too_many_arguments)]
    fn run_with_aux(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::RenderPipeline,
        layout: &wgpu::BindGroupLayout,
        src: &wgpu::Texture,
        aux_view: &wgpu::TextureView,
        dst: &wgpu::Texture,
        mut uniforms: EffectUniformBuffer,
    ) {
        uniforms.v[3][3] = if self.srgb { 1.0 } else { 0.0 };
        let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("effect-uniforms"),
            contents: bytemuck::bytes_of(&uniforms),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let src_view = src.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("effect-aux-bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(aux_view),
                },
            ],
        });
        self.draw(encoder, pipeline, &bind_group, dst);
    }

    fn draw(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::RenderPipeline,
        bind_group: &wgpu::BindGroup,
        dst: &wgpu::Texture,
    ) {
        let dst_view = dst.create_view(&wgpu::TextureViewDescriptor::default());
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("effect-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &dst_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
        });
        rpass.set_pipeline(pipeline);
        rpass.set_bind_group(0, bind_group, &[]);
        rpass.draw(0..3, 0..1);
    }

    fn acquire(
        &self,
        device: &wgpu::Device,
        pool: &mut Vec<wgpu::Texture>,
        width: u32,
        height: u32,
    ) -> wgpu::Texture {
        if let Some(i) = pool
            .iter()
            .position(|t| t.width() == width && t.height() == height)
        {
            return pool.swap_remove(i);
        }
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("effect-temp"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
    }

    /// Glow: bright-region extract → separable Gaussian blur → additive
    /// combine with the original. Matches the CPU path's structure.
    #[allow(clippy::too_many_arguments)]
    fn apply_glow(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::Texture,
        dst: &wgpu::Texture,
        pass: &EffectPassDescriptor,
        width: u32,
        height: u32,
        pool: &mut Vec<wgpu::Texture>,
    ) -> bool {
        let radius = uniform_f32(pass, "radius", 10.0).max(0.5);
        let intensity = uniform_f32(pass, "intensity", 0.5);

        let t1 = self.acquire(device, pool, width, height);
        let t2 = self.acquire(device, pool, width, height);

        let mut u = EffectUniformBuffer { v: [[0.0; 4]; 4] };
        u.v[1][0] = width as f32;
        u.v[1][1] = height as f32;
        self.run_single(device, encoder, src, &t1, "glow-extract", u, width, height);

        let mut blur_h = u;
        blur_h.v[0] = [radius, 0.0, 1.0, 0.0]; // sigma, _, dir.x, dir.y
        self.run_single(device, encoder, &t1, &t2, "gaussian-blur", blur_h, width, height);
        let mut blur_v = u;
        blur_v.v[0] = [radius, 0.0, 0.0, 1.0];
        self.run_single(device, encoder, &t2, &t1, "gaussian-blur", blur_v, width, height);

        let mut combine = u;
        combine.v[0][0] = intensity;
        let aux_view = t1.create_view(&wgpu::TextureViewDescriptor::default());
        self.run_with_aux(
            device,
            encoder,
            &self.dual_pipelines["glow-combine"],
            &self.dual_bind_group_layout,
            src,
            &aux_view,
            dst,
            combine,
        );

        pool.push(t1);
        pool.push(t2);
        true
    }

    /// Color curves: compose (master ∘ channel) LUTs on the CPU, upload as
    /// a 256×1 RGBA texture, remap per channel on the GPU.
    #[allow(clippy::too_many_arguments)]
    fn apply_color_curves(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::Texture,
        dst: &wgpu::Texture,
        pass: &EffectPassDescriptor,
        width: u32,
        height: u32,
    ) -> bool {
        let lut_m = curve_to_lut(&uniform_vec(pass, "curve_master"));
        let lut_r = curve_to_lut(&uniform_vec(pass, "curve_r"));
        let lut_g = curve_to_lut(&uniform_vec(pass, "curve_g"));
        let lut_b = curve_to_lut(&uniform_vec(pass, "curve_b"));
        let mut data = vec![0u8; 256 * 4];
        for i in 0..256 {
            data[i * 4] = lut_m[lut_r[i] as usize];
            data[i * 4 + 1] = lut_m[lut_g[i] as usize];
            data[i * 4 + 2] = lut_m[lut_b[i] as usize];
            data[i * 4 + 3] = 255;
        }
        // Plain Unorm so textureLoad returns the LUT bytes unconverted.
        let lut_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("curves-lut"),
            size: wgpu::Extent3d {
                width: 256,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &lut_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256 * 4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 256,
                height: 1,
                depth_or_array_layers: 1,
            },
        );

        let mut u = EffectUniformBuffer { v: [[0.0; 4]; 4] };
        u.v[1][0] = width as f32;
        u.v[1][1] = height as f32;
        let aux_view = lut_tex.create_view(&wgpu::TextureViewDescriptor::default());
        self.run_with_aux(
            device,
            encoder,
            &self.dual_pipelines["color-curves"],
            &self.dual_bind_group_layout,
            src,
            &aux_view,
            dst,
            u,
        );
        true
    }

    /// 3D LUT: parse the .cube file (cached per path), upload as a 3D
    /// texture, hardware-trilinear sample on the GPU.
    #[allow(clippy::too_many_arguments)]
    fn apply_lut3d(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::Texture,
        dst: &wgpu::Texture,
        pass: &EffectPassDescriptor,
        width: u32,
        height: u32,
    ) -> bool {
        let path: String = uniform_vec(pass, "lut_path")
            .iter()
            .filter_map(|&c| char::from_u32(c as u32))
            .collect();
        if path.is_empty() {
            return false;
        }
        if !self.lut3d_cache.contains_key(&path) {
            let lut = load_cube_lut(device, queue, &path);
            if lut.is_none() {
                eprintln!("[effects] failed to load 3D LUT: {path}");
            }
            self.lut3d_cache.insert(path.clone(), lut);
        }
        let Some(Some(lut)) = self.lut3d_cache.get(&path) else {
            // Broken LUT: treat as a handled no-op (matches the CPU path).
            let u = {
                let mut u = EffectUniformBuffer { v: [[0.0; 4]; 4] };
                u.v[0][0] = 0.0;
                u
            };
            return self.run_single(device, encoder, src, dst, "brightness", u, width, height);
        };

        let mut u = EffectUniformBuffer { v: [[0.0; 4]; 4] };
        u.v[0] = [
            lut.domain_min[0],
            lut.domain_min[1],
            lut.domain_min[2],
            lut.size as f32,
        ];
        u.v[2] = [lut.domain_max[0], lut.domain_max[1], lut.domain_max[2], 0.0];
        let aux_view = lut.texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.run_with_aux(
            device,
            encoder,
            &self.lut3d_pipeline,
            &self.lut3d_bind_group_layout,
            src,
            &aux_view,
            dst,
            u,
        );
        true
    }
}

fn uniform_vec(pass: &EffectPassDescriptor, key: &str) -> Vec<f32> {
    pass.uniforms
        .get(key)
        .and_then(|v| match v {
            EffectUniformValueDescriptor::Vector(v) => Some(v.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// Build a 256-entry LUT from flat `[x, y, x, y, …]` control points in
/// 0..255 (piecewise linear — same as the CPU path).
fn curve_to_lut(flat: &[f32]) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let pts: Vec<[f32; 2]> = flat.chunks_exact(2).map(|c| [c[0], c[1]]).collect();
    if pts.len() < 2 {
        for (i, v) in lut.iter_mut().enumerate() {
            *v = i as u8;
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

/// Parse a .cube file and upload it as an `Rgba8Unorm` 3D texture
/// (red-fastest ordering per the .cube standard).
fn load_cube_lut(device: &wgpu::Device, queue: &wgpu::Queue, path: &str) -> Option<GpuLut3d> {
    let text = std::fs::read_to_string(path).ok()?;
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
            "TITLE" | "LUT_1D_SIZE" => continue,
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

    let mut bytes = Vec::with_capacity(size * size * size * 4);
    for rgb in &data {
        for c in rgb {
            bytes.push((c.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
        bytes.push(255);
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("lut3d"),
        size: wgpu::Extent3d {
            width: size as u32,
            height: size as u32,
            depth_or_array_layers: size as u32,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size as u32 * 4),
            rows_per_image: Some(size as u32),
        },
        wgpu::Extent3d {
            width: size as u32,
            height: size as u32,
            depth_or_array_layers: size as u32,
        },
    );
    Some(GpuLut3d {
        texture,
        size: size as u32,
        domain_min,
        domain_max,
    })
}
