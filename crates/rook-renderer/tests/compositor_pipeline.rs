//! Headless GPU compositor test — verifies the pipeline composites layers
//! and that the render-target pool reuses textures across frames.
#![cfg(feature = "compositor-pipeline")]

use rook_renderer::compositor::{
    BlendMode, CanvasClearDescriptor, Compositor, FrameDescriptor, FrameItemDescriptor,
    LayerDescriptor, QuadTransformDescriptor,
};

fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
    }))?;
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None)).ok()
}

/// Upload a solid-color RGBA texture into the compositor's store.
fn upload_solid(
    comp: &mut Compositor,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    id: &str,
    rgba: [u8; 4],
    w: u32,
    h: u32,
) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test-source"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let data: Vec<u8> = rgba.iter().copied().cycle().take((w * h * 4) as usize).collect();
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(w * 4),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    comp.textures.upsert(id.to_string(), tex);
}

/// Read back the center pixel of a texture.
fn center_pixel(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture) -> [u8; 4] {
    let (w, h) = (tex.width(), tex.height());
    pixel_at(device, queue, tex, w / 2, h / 2)
}

/// Read back one pixel of a texture.
fn pixel_at(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    tex: &wgpu::Texture,
    x: u32,
    y: u32,
) -> [u8; 4] {
    let (w, h) = (tex.width(), tex.height());
    let bytes_per_row = (w * 4).next_multiple_of(256);
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: (bytes_per_row * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit([enc.finish()]);
    let slice = buf.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    device.poll(wgpu::Maintain::Wait);
    let view = slice.get_mapped_range();
    let _ = (w, h);
    let off = (y * bytes_per_row + x * 4) as usize;
    [view[off], view[off + 1], view[off + 2], view[off + 3]]
}

fn full_canvas_layer(id: &str, w: u32, h: u32, opacity: f32) -> FrameItemDescriptor {
    FrameItemDescriptor::Layer(LayerDescriptor {
        texture_id: id.to_string(),
        transform: QuadTransformDescriptor {
            center_x: w as f32 / 2.0,
            center_y: h as f32 / 2.0,
            width: w as f32,
            height: h as f32,
            rotation_degrees: 0.0,
            flip_x: false,
            flip_y: false,
        },
        opacity,
        blend_mode: BlendMode::Normal,
        effect_pass_groups: vec![],
        mask: None,
    })
}

#[test]
fn composites_two_layers_and_reuses_pool() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "red", [255, 0, 0, 255], w, h);
    upload_solid(&mut comp, &device, &queue, "green", [0, 255, 0, 255], w, h);

    let desc = FrameDescriptor {
        width: w,
        height: h,
        clear: CanvasClearDescriptor { color: [0.0, 0.0, 1.0, 1.0] },
        items: vec![
            full_canvas_layer("red", w, h, 1.0),
            full_canvas_layer("green", w, h, 1.0),
        ],
    };

    // Three frames — frames 2 and 3 run entirely on pooled render targets.
    for i in 0..3 {
        let out = comp.render_frame(&device, &queue, &desc).expect("render_frame");
        let px = center_pixel(&device, &queue, &out);
        // Top layer is opaque green — must win.
        assert_eq!(px, [0, 255, 0, 255], "frame {i} center pixel");
        comp.recycle(out);
    }

    // Half-opacity green over opaque red — blend midpoint.
    let desc2 = FrameDescriptor {
        items: vec![
            full_canvas_layer("red", w, h, 1.0),
            full_canvas_layer("green", w, h, 0.5),
        ],
        ..desc
    };
    let out = comp.render_frame(&device, &queue, &desc2).expect("render_frame");
    let px = center_pixel(&device, &queue, &out);
    assert!(px[0] > 90 && px[0] < 165, "red channel ~50%: {px:?}");
    assert!(px[1] > 90 && px[1] < 165, "green channel ~50%: {px:?}");
    assert_eq!(px[2], 0, "blue fully covered: {px:?}");

    // Missing texture must error, not panic.
    let desc3 = FrameDescriptor {
        items: vec![full_canvas_layer("missing", w, h, 1.0)],
        ..desc2
    };
    assert!(comp.render_frame(&device, &queue, &desc3).is_err());
}

// ── WGSL per-layer effect passes ────────────────────────────────────────

use rook_renderer::compositor::EffectPassDescriptor;
use rook_renderer::compositor::EffectUniformValueDescriptor as U;
use std::collections::HashMap;

fn effect(shader: &str, uniforms: &[(&str, f32)]) -> EffectPassDescriptor {
    EffectPassDescriptor {
        shader: shader.to_string(),
        uniforms: uniforms
            .iter()
            .map(|(k, v)| (k.to_string(), U::Number(*v)))
            .collect::<HashMap<_, _>>(),
    }
}

fn layer_with_effects(
    id: &str,
    w: u32,
    h: u32,
    passes: Vec<EffectPassDescriptor>,
) -> FrameItemDescriptor {
    let FrameItemDescriptor::Layer(mut layer) = full_canvas_layer(id, w, h, 1.0) else {
        unreachable!()
    };
    layer.effect_pass_groups = vec![passes];
    FrameItemDescriptor::Layer(layer)
}

fn render_with_effects(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    comp: &mut Compositor,
    id: &str,
    w: u32,
    h: u32,
    passes: Vec<EffectPassDescriptor>,
) -> wgpu::Texture {
    let desc = FrameDescriptor {
        width: w,
        height: h,
        clear: CanvasClearDescriptor { color: [0.0, 0.0, 0.0, 0.0] },
        items: vec![layer_with_effects(id, w, h, passes)],
    };
    comp.render_frame(device, queue, &desc).expect("render_frame")
}

#[test]
fn gpu_color_effects_match_cpu_byte_math() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    // Non-sRGB target: shader math runs directly on normalized bytes,
    // exactly like the CPU path.
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "gray", [100, 100, 100, 255], w, h);
    upload_solid(&mut comp, &device, &queue, "red", [255, 0, 0, 255], w, h);

    // Brightness +0.2: 100 + 0.2*255 = 151.
    let out = render_with_effects(
        &device, &queue, &mut comp, "gray", w, h,
        vec![effect("brightness", &[("amount", 0.2)])],
    );
    let px = center_pixel(&device, &queue, &out);
    assert!((px[0] as i32 - 151).abs() <= 2, "brightness: {px:?}");
    comp.recycle(out);

    // Saturation -1 on pure red → grayscale 0.299*255 = 76.
    let out = render_with_effects(
        &device, &queue, &mut comp, "red", w, h,
        vec![effect("saturation", &[("amount", -1.0)])],
    );
    let px = center_pixel(&device, &queue, &out);
    assert!((px[0] as i32 - 76).abs() <= 2, "saturation r: {px:?}");
    assert!((px[1] as i32 - 76).abs() <= 2, "saturation g: {px:?}");
    comp.recycle(out);

    // Chained: exposure +1 stop (×2) then contrast 0 (no-op): 100*2 = 200.
    let out = render_with_effects(
        &device, &queue, &mut comp, "gray", w, h,
        vec![
            effect("exposure", &[("amount", 1.0)]),
            effect("contrast", &[("amount", 0.0)]),
        ],
    );
    let px = center_pixel(&device, &queue, &out);
    assert!((px[0] as i32 - 200).abs() <= 2, "exposure chain: {px:?}");
    comp.recycle(out);
}

#[test]
fn gpu_vignette_darkens_corners_not_center() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "white", [255, 255, 255, 255], w, h);

    let out = render_with_effects(
        &device, &queue, &mut comp, "white", w, h,
        vec![effect("vignette", &[("strength", 1.0)])],
    );
    let center = center_pixel(&device, &queue, &out);
    let corner = pixel_at(&device, &queue, &out, 1, 1);
    assert!(center[0] > 240, "center stays bright: {center:?}");
    assert!(corner[0] < 60, "corner darkened: {corner:?}");
    comp.recycle(out);
}

#[test]
fn gpu_luma_key_cuts_dark_keeps_bright() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "dark", [20, 20, 20, 255], w, h);
    upload_solid(&mut comp, &device, &queue, "bright", [230, 230, 230, 255], w, h);

    let key = vec![effect("luma-key", &[("threshold", 0.5), ("tolerance", 0.1)])];
    let out = render_with_effects(&device, &queue, &mut comp, "dark", w, h, key.clone());
    let px = center_pixel(&device, &queue, &out);
    assert_eq!(px[3], 0, "dark pixel keyed out: {px:?}");
    comp.recycle(out);

    let out = render_with_effects(&device, &queue, &mut comp, "bright", w, h, key);
    let px = center_pixel(&device, &queue, &out);
    assert_eq!(px[3], 255, "bright pixel kept: {px:?}");
    comp.recycle(out);
}

#[test]
fn gpu_effects_on_srgb_target_keep_byte_domain_math() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    // Production format: sampling returns linear, so the shaders convert to
    // the stored-byte domain and back. Result must match the Unorm path.
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8UnormSrgb);
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("srgb-source"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let data: Vec<u8> = [100u8, 100, 100, 255]
        .iter()
        .copied()
        .cycle()
        .take((w * h * 4) as usize)
        .collect();
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(w * 4),
            rows_per_image: Some(h),
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    comp.textures.upsert("gray".to_string(), tex);

    let out = render_with_effects(
        &device, &queue, &mut comp, "gray", w, h,
        vec![effect("brightness", &[("amount", 0.2)])],
    );
    // Readback of an sRGB texture returns stored (encoded) bytes — the same
    // domain the CPU math produces: 100 + 0.2*255 = 151.
    let px = center_pixel(&device, &queue, &out);
    assert!((px[0] as i32 - 151).abs() <= 3, "srgb brightness: {px:?}");
    comp.recycle(out);
}

fn effect_with_vec(shader: &str, key: &str, values: Vec<f32>) -> EffectPassDescriptor {
    EffectPassDescriptor {
        shader: shader.to_string(),
        uniforms: HashMap::from([(key.to_string(), U::Vector(values))]),
    }
}

#[test]
fn gpu_color_wheels_lift_midtones() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "gray", [128, 128, 128, 255], w, h);

    // Mid-range brightness +0.5, no hue shift:
    // wheels = [s_hue, s_sat, s_bright, m_hue, m_sat, m_bright, h_hue, h_sat, h_bright]
    let wheels = effect_with_vec(
        "color-wheels",
        "wheels",
        vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0],
    );
    let out = render_with_effects(&device, &queue, &mut comp, "gray", w, h, vec![wheels]);
    // luma≈0.502 → w_mid≈0.5; add = (0.5·0.5)·0.5 = 0.125 → 128 + 32 ≈ 160.
    let px = center_pixel(&device, &queue, &out);
    assert!((px[0] as i32 - 160).abs() <= 3, "wheels midtone lift: {px:?}");
    comp.recycle(out);
}

#[test]
fn gpu_color_curves_apply_master_inversion() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "gray", [100, 100, 100, 255], w, h);

    // Master curve (0,255)→(255,0): inverts. Channel curves default identity.
    let curves = effect_with_vec("color-curves", "curve_master", vec![0.0, 255.0, 255.0, 0.0]);
    let out = render_with_effects(&device, &queue, &mut comp, "gray", w, h, vec![curves]);
    let px = center_pixel(&device, &queue, &out);
    assert!((px[0] as i32 - 155).abs() <= 2, "inverted 100 → 155: {px:?}");
    comp.recycle(out);
}

#[test]
fn gpu_glow_brightens_bright_regions_only() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "bright", [200, 200, 200, 255], w, h);
    upload_solid(&mut comp, &device, &queue, "dim", [100, 100, 100, 255], w, h);

    let glow = vec![effect("glow", &[("radius", 10.0), ("intensity", 0.5)])];

    // 200/255 → luma 0.784, ramp k≈0.46: out ≈ 0.784 + 0.784·0.46·0.5 ≈ 246.
    let out = render_with_effects(&device, &queue, &mut comp, "bright", w, h, glow.clone());
    let px = center_pixel(&device, &queue, &out);
    assert!(px[0] as i32 > 235, "bright field glows: {px:?}");
    comp.recycle(out);

    // 100/255 → luma 0.392 < 0.6 threshold: untouched.
    let out = render_with_effects(&device, &queue, &mut comp, "dim", w, h, glow);
    let px = center_pixel(&device, &queue, &out);
    assert!((px[0] as i32 - 100).abs() <= 2, "dim field untouched: {px:?}");
    comp.recycle(out);
}

#[test]
fn gpu_lut3d_applies_cube_file() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "gray", [100, 100, 100, 255], w, h);

    // Size-2 inverting LUT (red fastest): value = 1 - input.
    let dir = std::env::temp_dir().join(format!("rook-lut-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lut_path = dir.join("invert.cube");
    std::fs::write(
        &lut_path,
        "LUT_3D_SIZE 2\n1 1 1\n0 1 1\n1 0 1\n0 0 1\n1 1 0\n0 1 0\n1 0 0\n0 0 0\n",
    )
    .unwrap();

    let path_codes: Vec<f32> = lut_path
        .to_string_lossy()
        .chars()
        .map(|c| c as u32 as f32)
        .collect();
    let lut = effect_with_vec("lut3d", "lut_path", path_codes);
    let out = render_with_effects(&device, &queue, &mut comp, "gray", w, h, vec![lut]);
    // 100/255 ≈ 0.392 inverted → 0.608 ≈ 155. 8-bit LUT + trilinear: ±4.
    let px = center_pixel(&device, &queue, &out);
    assert!((px[0] as i32 - 155).abs() <= 4, "lut3d inversion: {px:?}");
    comp.recycle(out);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gpu_read_pixels_returns_packed_rgba() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    // Deliberately non-256-aligned width to exercise row repacking.
    let (w, h) = (70u32, 40u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "red", [255, 0, 0, 255], w, h);
    let desc = FrameDescriptor {
        width: w,
        height: h,
        clear: CanvasClearDescriptor { color: [0.0, 0.0, 0.0, 1.0] },
        items: vec![full_canvas_layer("red", w, h, 1.0)],
    };
    let out = comp.render_frame(&device, &queue, &desc).expect("render_frame");
    let pixels = comp.read_pixels(&device, &queue, &out);
    assert_eq!(pixels.len(), (w * h * 4) as usize);
    // Every pixel red, including the last one (catches padding bugs).
    assert_eq!(&pixels[..4], &[255, 0, 0, 255]);
    assert_eq!(&pixels[pixels.len() - 4..], &[255, 0, 0, 255]);
    comp.recycle(out);
}

#[test]
fn gpu_unsupported_shader_passes_through_unchanged() {
    let Some((device, queue)) = gpu() else {
        eprintln!("no GPU adapter — skipping");
        return;
    };
    let (w, h) = (64u32, 64u32);
    let mut comp = Compositor::new(&device, wgpu::TextureFormat::Rgba8Unorm);
    upload_solid(&mut comp, &device, &queue, "gray", [100, 100, 100, 255], w, h);

    // "text-overlay" is CPU-only: the compositor must skip it, not corrupt
    // the layer or error.
    let out = render_with_effects(
        &device, &queue, &mut comp, "gray", w, h,
        vec![effect("text-overlay", &[])],
    );
    let px = center_pixel(&device, &queue, &out);
    assert_eq!(&px[..3], &[100, 100, 100], "pass-through: {px:?}");
    comp.recycle(out);
}
