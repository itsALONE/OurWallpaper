use crate::config::{AppConfig, CustomWallpaperKind, VideoScaling};
use crate::engine::scene3d::{
    GpuParallaxSceneState, GpuScene3DState, ParallaxPipelines, Scene3DPipelines, Scene3DSource,
};
use crate::engine::shaders::{BUILTIN_SHADERS, BuiltinShader, find_builtin};
use crate::engine::uniforms::{ShaderUniforms, apply_visual_grade_cpu, clamp_visual_params};
use crate::engine::video::{extract_first_frame_bgra, extract_frame_at_pct_bgra_cancellable};
use anyhow::{Context, Result};
use image::imageops::{FilterType, crop_imm, resize};
use image::{ImageBuffer, Rgba};
use std::collections::HashMap;
use std::path::Path;
use wgpu::util::DeviceExt;

pub const THUMB_WIDTH: u32 = 640;
pub const THUMB_HEIGHT: u32 = 360;
pub const BUILTIN_THUMB_COUNT: usize = BUILTIN_SHADERS.len();

/// Render crisp offscreen `640×360` RGBA snapshots of the built-in shader (`Starfield Nebula`)
/// using the provided `wgpu` device & queue (zero extra GPU devices created when shared with eframe).
pub fn render_builtin_shader_thumbnails(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Result<HashMap<String, Vec<u8>>> {
    let mut results = HashMap::with_capacity(BUILTIN_THUMB_COUNT);
    render_builtin_shader_thumbnails_streaming(device, queue, |id, rgba| {
        results.insert(id, rgba);
    })?;
    Ok(results)
}

/// Stream crisp offscreen `640×360` RGBA snapshots one by one to a callback (ideal for async UI background threads).
pub fn render_builtin_shader_thumbnails_streaming<F>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    mut on_ready: F,
) -> Result<()>
where
    F: FnMut(String, Vec<u8>),
{
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let unpadded_row = THUMB_WIDTH * 4; // 2560 bytes
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT; // 256 bytes
    let padded_row = unpadded_row.div_ceil(align) * align; // 2560 bytes

    let target_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("OurWallpaper Offscreen Thumbnail Texture"),
        size: wgpu::Extent3d {
            width: THUMB_WIDTH,
            height: THUMB_HEIGHT,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target_tex.create_view(&wgpu::TextureViewDescriptor::default());

    let readback_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("OurWallpaper Thumbnail Readback Buffer"),
        size: (padded_row * THUMB_HEIGHT) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("Thumbnail Shader BGL"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT | wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    });

    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("Thumbnail Pipeline Layout"),
        bind_group_layouts: &[Some(&bgl)],
        immediate_size: 0,
    });

    for shader in BUILTIN_SHADERS {
        let rgba = render_single_shader_thumb(
            device,
            queue,
            shader,
            format,
            &bgl,
            &pipeline_layout,
            &target_tex,
            &target_view,
            &readback_buf,
            unpadded_row,
            padded_row,
        )?;
        on_ready(shader.id.to_string(), rgba);
    }

    Ok(())
}

static HEADLESS_GPU_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// RAII headless `wgpu` context that serializes concurrent offscreen DX12/WARP
/// initialization/teardown and guarantees `queue` & `device` drop before `_adapter`
/// and `_instance`, preventing `d3d12warp.dll` / FXC race crashes on headless hosts.
struct HeadlessGpu {
    queue: wgpu::Queue,
    device: wgpu::Device,
    _adapter: wgpu::Adapter,
    _instance: wgpu::Instance,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
pub(crate) fn with_test_device(run: impl FnOnce(&wgpu::Device, &wgpu::Queue)) {
    let gpu = create_headless_thumb_device().expect("headless test GPU");
    run(&gpu.device, &gpu.queue);
}

fn create_headless_thumb_device() -> Result<HeadlessGpu> {
    let lock = HEADLESS_GPU_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Try DX12 first so we avoid loading the Vulkan ICD (~120 MB extra RAM) when DX12 is available.
    for backend in [wgpu::Backends::DX12, wgpu::Backends::VULKAN] {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = backend;
        desc.flags = wgpu::InstanceFlags::empty();
        desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        let instance = wgpu::Instance::new(desc);

        let adapter_opt = pollster::block_on(instance.request_adapter(
            &wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: false,
                ..Default::default()
            },
        ))
        .ok()
        .or_else(|| {
            // Headless Windows CI runners (no hardware GPU) provide Microsoft Basic Render Driver (WARP).
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: true,
                ..Default::default()
            }))
            .ok()
        });
        let Some(adapter) = adapter_opt else {
            continue;
        };

        if let Ok((device, queue)) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("OurWallpaper Thumbnail Device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults()
                    .using_resolution(adapter.limits()),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            }))
        {
            return Ok(HeadlessGpu {
                queue,
                device,
                _adapter: adapter,
                _instance: instance,
                _lock: lock,
            });
        }
    }

    anyhow::bail!("No GPU adapter available for offscreen thumbnails")
}

/// Fallback helper that creates a temporary headless `wgpu` device if no shared device is available.
pub fn render_builtin_shader_thumbnails_headless() -> Result<HashMap<String, Vec<u8>>> {
    let gpu = create_headless_thumb_device()?;
    render_builtin_shader_thumbnails(&gpu.device, &gpu.queue)
}

/// Render an offscreen `640×360` `wgpu` 3D preview thumbnail of any imported `.glb` or `.gltf` model.
pub fn render_3d_model_thumbnail_rgba(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    model_path: &Path,
) -> Result<Vec<u8>> {
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let unpadded_row = THUMB_WIDTH * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_row = unpadded_row.div_ceil(align) * align;

    let target_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("3D Model Thumbnail Target"),
        size: wgpu::Extent3d {
            width: THUMB_WIDTH,
            height: THUMB_HEIGHT,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let readback_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("3D Model Thumbnail Readback"),
        size: (padded_row * THUMB_HEIGHT) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let pipes = Scene3DPipelines::new(device, queue, format);
    render_scene3d_thumb_into(
        device,
        queue,
        &pipes,
        Scene3DSource::GltfPath(model_path.to_path_buf()),
        1.1,
        &target_tex,
        &target_view,
        &readback_buf,
        unpadded_row,
        padded_row,
    )
}

pub fn render_3d_model_thumbnail_headless(model_path: &Path) -> Result<Vec<u8>> {
    let gpu = create_headless_thumb_device()?;
    render_3d_model_thumbnail_rgba(&gpu.device, &gpu.queue, model_path)
}

/// Render an offscreen `640×360` `wgpu` preview thumbnail of a 2.5D/3D Multi-Layer Parallax Scene.
pub fn render_parallax_thumbnail_rgba(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    manifest_path: &Path,
) -> Result<Vec<u8>> {
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let unpadded_row = THUMB_WIDTH * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_row = unpadded_row.div_ceil(align) * align;

    let target_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Parallax Thumbnail Target"),
        size: wgpu::Extent3d {
            width: THUMB_WIDTH,
            height: THUMB_HEIGHT,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let readback_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Parallax Thumbnail Readback"),
        size: (padded_row * THUMB_HEIGHT) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let pipes = ParallaxPipelines::new(device, format);
    let mut state = GpuParallaxSceneState::load(device, queue, &pipes, manifest_path)?;
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("Parallax Thumb Encoder"),
    });
    state.render(
        queue,
        &pipes,
        &mut encoder,
        &target_view,
        THUMB_WIDTH,
        THUMB_HEIGHT,
        1.2,
        1.0,
        0.58,
        0.46,
        1.0,
        1.0,
        [1.0, 1.0, 0.0, 1.0],
    );
    readback_texture_rgba(
        device,
        queue,
        encoder,
        &target_tex,
        &readback_buf,
        unpadded_row,
        padded_row,
    )
}

pub fn render_parallax_thumbnail_headless(manifest_path: &Path) -> Result<Vec<u8>> {
    let gpu = create_headless_thumb_device()?;
    render_parallax_thumbnail_rgba(&gpu.device, &gpu.queue, manifest_path)
}

/// Load a `640×360` preview thumbnail for a `3D Web` (`index.html`) wallpaper:
/// Uses `preview.jpg`/`preview.png`/`preview.webp` in the scene folder when available,
/// otherwise generates a crisp dark obsidian 3D WebGL wireframe studio preview.
pub fn extract_web3d_thumbnail_rgba(html_path: &Path) -> Result<Vec<u8>> {
    if let Some(dir) = html_path.parent() {
        for cand in [
            "preview.jpg",
            "preview.png",
            "preview.webp",
            "thumbnail.jpg",
            "thumbnail.png",
            "cover.jpg",
            "cover.png",
        ] {
            let p = dir.join(cand);
            if p.is_file()
                && crate::engine::local_files::inside(dir, &p)
                && let Ok(img) = load_still(&p)
            {
                let rgba = img;
                let (w, h) = rgba.dimensions();
                if w > 0 && h > 0 {
                    return Ok(resize_rgba_cover(
                        rgba.as_raw(),
                        w,
                        h,
                        THUMB_WIDTH,
                        THUMB_HEIGHT,
                    ));
                }
            }
        }
    }

    // Crisp procedural dark obsidian WebGL 3D grid + glowing cube emblem preview
    let mut out = vec![0u8; (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize];
    for y in 0..THUMB_HEIGHT {
        let v = y as f32 / THUMB_HEIGHT as f32;
        for x in 0..THUMB_WIDTH {
            let u = x as f32 / THUMB_WIDTH as f32;
            let cx = (u - 0.5) * (THUMB_WIDTH as f32 / THUMB_HEIGHT as f32);
            let cy = v - 0.5;
            let dist = (cx * cx + cy * cy).sqrt();

            let mut r = 10.0 + (1.0 - v) * 14.0;
            let mut g = 14.0 + (1.0 - v) * 20.0;
            let mut b = 26.0 + (1.0 - v) * 34.0;

            // Perspective grid on lower half
            if v > 0.48 {
                let z = 1.0 / ((v - 0.44).max(0.02));
                let gx = (cx * z * 1.6).fract().abs();
                let gz = (z * 0.45).fract().abs();
                let line = if gx < 0.05 || gx > 0.95 || gz < 0.06 || gz > 0.94 {
                    (1.0 - (v - 0.48) * 0.6).clamp(0.0, 1.0) * 0.55
                } else {
                    0.0
                };
                r += 48.0 * line;
                g += 155.0 * line;
                b += 240.0 * line;
            }

            // Glowing isometric diamond / WebGL prism center
            let diamond = cx.abs() * 0.85 + (cy + 0.06).abs();
            let halo = (-dist * dist * 6.5).exp();
            r += 75.0 * halo;
            g += 135.0 * halo;
            b += 245.0 * halo;

            if (diamond - 0.24).abs() < 0.015 {
                r += 110.0;
                g += 200.0;
                b += 255.0;
            }

            let idx = ((y * THUMB_WIDTH + x) * 4) as usize;
            out[idx] = r.clamp(0.0, 255.0) as u8;
            out[idx + 1] = g.clamp(0.0, 255.0) as u8;
            out[idx + 2] = b.clamp(0.0, 255.0) as u8;
            out[idx + 3] = 255;
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn render_scene3d_thumb_into(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pipelines: &Scene3DPipelines,
    source: Scene3DSource,
    preview_time: f32,
    target_tex: &wgpu::Texture,
    target_view: &wgpu::TextureView,
    readback_buf: &wgpu::Buffer,
    unpadded_row: u32,
    padded_row: u32,
) -> Result<Vec<u8>> {
    let mut state = GpuScene3DState::from_source(
        device,
        queue,
        pipelines,
        source,
        THUMB_WIDTH,
        THUMB_HEIGHT,
    )?;
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("Scene3D Thumb Encoder"),
    });
    state.render(
        device,
        queue,
        pipelines,
        &mut encoder,
        target_view,
        THUMB_WIDTH,
        THUMB_HEIGHT,
        preview_time,
        1.0,
        0.64,
        0.44,
        1.0,
        1.0,
        [1.0, 1.0, 0.0, 1.0],
    );
    readback_texture_rgba(
        device,
        queue,
        encoder,
        target_tex,
        readback_buf,
        unpadded_row,
        padded_row,
    )
}

pub(crate) fn readback_texture_rgba(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    mut encoder: wgpu::CommandEncoder,
    target_tex: &wgpu::Texture,
    readback_buf: &wgpu::Buffer,
    unpadded_row: u32,
    padded_row: u32,
) -> Result<Vec<u8>> {
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: target_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: readback_buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(target_tex.height()),
            },
        },
        wgpu::Extent3d {
            width: target_tex.width(),
            height: target_tex.height(),
            depth_or_array_layers: 1,
        },
    );

    queue.submit(Some(encoder.finish()));

    let slice = readback_buf.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    rx.recv()
        .context("Thumbnail GPU readback channel closed")?
        .context("Failed to map GPU thumbnail buffer")?;

    let mapped = slice
        .get_mapped_range()
        .context("Failed to read mapped GPU thumbnail buffer")?;
    let mut rgba = Vec::with_capacity((unpadded_row * target_tex.height()) as usize);
    for y in 0..target_tex.height() as usize {
        let start = y * padded_row as usize;
        let end = start + unpadded_row as usize;
        rgba.extend_from_slice(&mapped[start..end]);
    }
    drop(mapped);
    readback_buf.unmap();

    Ok(rgba)
}

#[allow(clippy::too_many_arguments)]
fn render_single_shader_thumb(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    shader: &BuiltinShader,
    format: wgpu::TextureFormat,
    bgl: &wgpu::BindGroupLayout,
    pipeline_layout: &wgpu::PipelineLayout,
    target_tex: &wgpu::Texture,
    target_view: &wgpu::TextureView,
    readback_buf: &wgpu::Buffer,
    unpadded_row: u32,
    padded_row: u32,
) -> Result<Vec<u8>> {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(shader.id),
        source: wgpu::ShaderSource::Wgsl(shader.wgsl_source.into()),
    });

    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(shader.id),
        layout: Some(pipeline_layout),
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
        multiview_mask: None,
        cache: None,
    });

    // Match live desktop shader uniforms 1:1 (audio uniforms permanently zeroed).
    let uniforms = ShaderUniforms {
        i_resolution: [
            THUMB_WIDTH as f32,
            THUMB_HEIGHT as f32,
            THUMB_WIDTH as f32 / THUMB_HEIGHT as f32,
            1.0,
        ],
        i_time_params: [shader.preview_time, 1.0 / 60.0, 240.0, 0.0],
        i_mouse: [
            THUMB_WIDTH as f32 * 0.62,
            THUMB_HEIGHT as f32 * 0.54,
            0.62,
            0.54,
        ],
        i_audio_levels: [0.0; 4],
        i_audio: [[0.0; 4]; 16],
    };

    let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("Thumbnail Uniform Buffer"),
        contents: bytemuck::bytes_of(&uniforms),
        usage: wgpu::BufferUsages::UNIFORM,
    });

    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("Thumbnail Uniform BindGroup"),
        layout: bgl,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: uniform_buf.as_entire_binding(),
        }],
    });

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("Thumbnail Render Encoder"),
    });

    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Thumbnail Pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }

    readback_texture_rgba(
        device,
        queue,
        encoder,
        target_tex,
        readback_buf,
        unpadded_row,
        padded_row,
    )
}

// Match video_blit.wgsl when the user explicitly exports a Windows boot frame.
// Crop before resizing, so zoom never creates a supersized intermediate.
fn compose_framed_still(
    image: &image::RgbaImage, w: u32, h: u32, tuning: crate::config::WallpaperTuning,
) -> Vec<u8> {
    let f = tuning.framing.sanitized();
    let ratio = (w as f32 * image.height() as f32) / (h as f32 * image.width() as f32);
    let axis = |size: u32, target: u32, aspect: f32, focal: f32| {
        let extent = match tuning.fit_mode {
            VideoScaling::Fill => aspect.min(1.0),
            VideoScaling::Fit => aspect.max(1.0),
            VideoScaling::Stretch => 1.0,
        } / f.zoom;
        let len = ((extent * size as f32).round() as u32).clamp(1, size);
        let start = ((focal * size as f32 - len as f32 * 0.5).round() as u32).min(size - len);
        let visible = ((target as f32 / extent).round() as u32).clamp(1, target);
        (start, len, visible)
    };
    let (x, cw, rw) = axis(image.width(), w, ratio, f.x);
    let (y, ch, rh) = axis(image.height(), h, 1.0 / ratio, f.y);
    let crop = crop_imm(image, x, y, cw, ch);
    let mut scaled = resize(&*crop, rw, rh, FilterType::Lanczos3);
    for px in scaled.pixels_mut() {
        let rgb = crate::engine::uniforms::apply_visual_grade_cpu(
            [px[0] as f32 / 255., px[1] as f32 / 255., px[2] as f32 / 255.],
            tuning.brightness, tuning.contrast, tuning.saturation,
        );
        *px = Rgba([(rgb[0] * 255.).round() as u8, (rgb[1] * 255.).round() as u8,
                    (rgb[2] * 255.).round() as u8, 255]);
    }
    if (rw, rh) == (w, h) {
        return scaled.into_raw();
    }
    let mut canvas = image::RgbaImage::from_pixel(w, h, Rgba([5, 5, 8, 255]));
    image::imageops::replace(&mut canvas, &scaled, ((w - rw) / 2).into(), ((h - rh) / 2).into());
    canvas.into_raw()
}

/// Decode only when loading a still, making its thumbnail or restoring lost VRAM.
/// Bound dimensions and decoder allocations before reading pixel data.
pub(crate) fn load_still(path: &Path) -> Result<image::RgbaImage> {
    let bytes = crate::engine::local_files::read_small(path, 96 * 1024 * 1024)?;
    Ok(decode_limited(&bytes, 36 * 1024 * 1024)?.into_rgba8())
}

pub(crate) fn decode_limited(bytes: &[u8], pixels: u64) -> Result<image::DynamicImage> {
    let open = || image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format();
    let (w, h) = open()?.into_dimensions()?;
    anyhow::ensure!(w > 0 && h > 0 && u64::from(w) * u64::from(h) <= pixels, "Image exceeds pixel budget");
    let mut reader = open()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader.decode()?)
}

/// Extract a real first-frame thumbnail from a local or downloaded video file
/// and center-crop/downsample it with `Lanczos3` to crisp `640×360` RGBA pixels.
pub fn extract_video_thumbnail_rgba(path: &str) -> Result<Vec<u8>> {
    let (src_w, src_h, bgra) = extract_first_frame_bgra(path)?;
    Ok(resize_bgra_cover_to_rgba(
        &bgra,
        src_w,
        src_h,
        THUMB_WIDTH,
        THUMB_HEIGHT,
    ))
}

/// Center-crop ("cover") and resample RGBA pixels using high-quality `FilterType::Lanczos3`.
pub(crate) fn resize_rgba_cover(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let dst_bytes = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|n| n.checked_mul(4))
        .unwrap_or(0);
    let src_bytes = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|n| n.checked_mul(4));
    let Some(src_bytes) = src_bytes else {
        return vec![0u8; dst_bytes];
    };
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || src_rgba.len() < src_bytes {
        return vec![0u8; dst_bytes];
    }

    let Some(img) = ImageBuffer::<Rgba<u8>, _>::from_raw(
        src_w,
        src_h,
        src_rgba[..src_bytes].to_vec(),
    ) else {
        return vec![0u8; dst_bytes];
    };

    let src_aspect = src_w as f64 / src_h as f64;
    let dst_aspect = dst_w as f64 / dst_h as f64;

    let (crop_x, crop_y, crop_w, crop_h) = if src_aspect > dst_aspect {
        let cw = ((src_h as f64 * dst_aspect).round() as u32).clamp(1, src_w);
        ((src_w - cw) / 2, 0, cw, src_h)
    } else {
        let ch = ((src_w as f64 / dst_aspect).round() as u32).clamp(1, src_h);
        (0, (src_h - ch) / 2, src_w, ch)
    };

    if src_w == dst_w && src_h == dst_h {
        return img.into_raw();
    }

    let cropped = crop_imm(&img, crop_x, crop_y, crop_w, crop_h).to_image();
    resize(&cropped, dst_w, dst_h, FilterType::Lanczos3).into_raw()
}

/// Center-crop ("cover") and resample BGRA pixels with `Lanczos3` to tightly packed opaque RGBA.
fn resize_bgra_cover_to_rgba(
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let dst_bytes = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|n| n.checked_mul(4))
        .unwrap_or(0);
    let Some(src_bytes) = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return vec![0u8; dst_bytes];
    };
    if src_bytes == 0 || src_bgra.len() < src_bytes {
        return vec![0u8; dst_bytes];
    }
    let mut rgba = vec![0u8; src_bytes];
    for (src_px, dst_px) in src_bgra[..src_bytes]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgba.as_chunks_mut::<4>().0.iter_mut())
    {
        dst_px[0] = src_px[2];
        dst_px[1] = src_px[1];
        dst_px[2] = src_px[0];
        dst_px[3] = 255;
    }
    resize_rgba_cover(&rgba, src_w, src_h, dst_w, dst_h)
}

/// Fit/letterbox, stretch, or cover-crop an RGBA buffer to `dst_w × dst_h` and apply GPU-matched
/// visual grading (`brightness`, `contrast`, `saturation`) for Seamless Static Boot Frame Sync.
#[allow(clippy::too_many_arguments)]
fn compose_static_frame_rgba(
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    fit: VideoScaling,
    brightness: f32,
    contrast: f32,
    saturation: f32,
) -> Vec<u8> {
    let mut out = match fit {
        VideoScaling::Fill => resize_rgba_cover(src_rgba, src_w, src_h, dst_w, dst_h),
        VideoScaling::Stretch => {
            if let Some(img) = ImageBuffer::<Rgba<u8>, _>::from_raw(src_w, src_h, src_rgba.to_vec())
            {
                resize(&img, dst_w, dst_h, FilterType::Lanczos3).into_raw()
            } else {
                vec![0u8; (dst_w * dst_h * 4) as usize]
            }
        }
        VideoScaling::Fit => {
            let mut canvas = vec![0u8; (dst_w * dst_h * 4) as usize];
            for px in canvas.as_chunks_mut::<4>().0 {
                px[0] = 5;
                px[1] = 5;
                px[2] = 8;
                px[3] = 255;
            }
            if src_w > 0
                && src_h > 0
                && let Some(img) =
                    ImageBuffer::<Rgba<u8>, _>::from_raw(src_w, src_h, src_rgba.to_vec())
            {
                let src_a = src_w as f64 / src_h as f64;
                let dst_a = dst_w as f64 / dst_h as f64;
                let (rw, rh) = if src_a > dst_a {
                    (dst_w, ((dst_w as f64 / src_a).round() as u32).clamp(1, dst_h))
                } else {
                    (((dst_h as f64 * src_a).round() as u32).clamp(1, dst_w), dst_h)
                };
                let scaled = resize(&img, rw, rh, FilterType::Lanczos3).into_raw();
                let ox = (dst_w - rw) / 2;
                let oy = (dst_h - rh) / 2;
                for y in 0..rh as usize {
                    let s0 = y * rw as usize * 4;
                    let d0 = ((oy as usize + y) * dst_w as usize + ox as usize) * 4;
                    canvas[d0..d0 + rw as usize * 4]
                        .copy_from_slice(&scaled[s0..s0 + rw as usize * 4]);
                }
            }
            canvas
        }
    };

    let needs_grade = (brightness - 1.0).abs() > 0.005
        || (contrast - 1.0).abs() > 0.005
        || (saturation - 1.0).abs() > 0.005;
    if needs_grade {
        for px in out.as_chunks_mut::<4>().0 {
            let graded = apply_visual_grade_cpu(
                [
                    px[0] as f32 / 255.0,
                    px[1] as f32 / 255.0,
                    px[2] as f32 / 255.0,
                ],
                brightness,
                contrast,
                saturation,
            );
            px[0] = (graded[0] * 255.0).round().clamp(0.0, 255.0) as u8;
            px[1] = (graded[1] * 255.0).round().clamp(0.0, 255.0) as u8;
            px[2] = (graded[2] * 255.0).round().clamp(0.0, 255.0) as u8;
            px[3] = 255;
        }
    }
    out
}

/// Render a crisp static desktop PNG frame (`1920×1080` or primary monitor resolution up to `2560×1440`)
/// of `wallpaper_id` honoring its saved visual tuning (`brightness`, `contrast`, `saturation`, `fit_mode`,
/// `trim_start_pct`) and save it atomically to `out_path` for `SPI_SETDESKWALLPAPER`.
pub fn render_static_sync_frame_png(
    config: &AppConfig,
    wallpaper_id: &str,
    out_path: &Path,
    shared: Option<&(wgpu::Device, wgpu::Queue)>,
) -> Result<()> {
    render_static_sync_frame_png_cancellable(config, wallpaper_id, out_path, shared, None)
}

/// Cancellable variant used by the daemon's background static-sync worker so file handles
/// are released promptly when a wallpaper is deleted or superseded.
pub fn render_static_sync_frame_png_cancellable(
    config: &AppConfig,
    wallpaper_id: &str,
    out_path: &Path,
    shared: Option<&(wgpu::Device, wgpu::Queue)>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<()> {
    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
        anyhow::bail!("Static frame sync cancelled");
    }
    let (_, _, pm_w, pm_h) = crate::platform::win32_desktop::primary_monitor_bounds();
    let dst_w = pm_w.clamp(1280, 2560);
    let dst_h = pm_h.clamp(720, 1440);
    let tuning = config.effective_tuning_for(wallpaper_id);
    let (brightness, contrast, saturation, blur_radius) = clamp_visual_params(
        tuning.brightness,
        tuning.contrast,
        tuning.saturation,
        tuning.blur,
    );

    let rgba: Vec<u8> = if let Some(cw) = config
        .custom_wallpapers
        .iter()
        .find(|w| w.id == wallpaper_id)
    {
        match cw.kind {
            CustomWallpaperKind::Video | CustomWallpaperKind::YouTubeVideo | CustomWallpaperKind::Image => {
                let image = if cw.kind == CustomWallpaperKind::Image {
                    load_still(Path::new(&cw.path))?
                } else {
                    let (sw, sh, mut bgra) =
                        extract_frame_at_pct_bgra_cancellable(
                            &cw.path,
                            tuning.trim_start_pct,
                            cancel,
                        )?;
                    for pixel in bgra.as_chunks_mut::<4>().0 {
                        pixel.swap(0, 2);
                        pixel[3] = 255;
                    }
                    image::RgbaImage::from_raw(sw, sh, bgra)
                        .ok_or_else(|| anyhow::anyhow!("Invalid video frame"))?
                };
                compose_framed_still(&image, dst_w, dst_h, tuning)
            }
            CustomWallpaperKind::Scene3D => {
                let thumb = match shared {
                    Some((device, queue)) => render_3d_model_thumbnail_rgba(device, queue, Path::new(&cw.path))?,
                    None => render_3d_model_thumbnail_headless(Path::new(&cw.path))?,
                };
                compose_static_frame_rgba(
                    &thumb,
                    THUMB_WIDTH,
                    THUMB_HEIGHT,
                    dst_w,
                    dst_h,
                    VideoScaling::Fill,
                    brightness,
                    contrast,
                    saturation,
                )
            }
            CustomWallpaperKind::Parallax3D => {
                let thumb = match shared {
                    Some((device, queue)) => render_parallax_thumbnail_rgba(device, queue, Path::new(&cw.path))?,
                    None => render_parallax_thumbnail_headless(Path::new(&cw.path))?,
                };
                compose_static_frame_rgba(
                    &thumb,
                    THUMB_WIDTH,
                    THUMB_HEIGHT,
                    dst_w,
                    dst_h,
                    VideoScaling::Fill,
                    brightness,
                    contrast,
                    saturation,
                )
            }
            CustomWallpaperKind::Web3D => {
                let thumb = extract_web3d_thumbnail_rgba(Path::new(&cw.path))?;
                compose_static_frame_rgba(
                    &thumb,
                    THUMB_WIDTH,
                    THUMB_HEIGHT,
                    dst_w,
                    dst_h,
                    VideoScaling::Fill,
                    brightness,
                    contrast,
                    saturation,
                )
            }
        }
    } else {
        let shader = find_builtin(wallpaper_id).unwrap_or(&BUILTIN_SHADERS[0]);
        let standalone;
        let (device, queue) = match shared {
            Some((device, queue)) => (device, queue),
            None => {
                standalone = create_headless_thumb_device()?;
                (&standalone.device, &standalone.queue)
            }
        };
        render_builtin_shader_frame_sized(
            device,
            queue,
            shader,
            dst_w,
            dst_h,
            brightness,
            [contrast, saturation, blur_radius, 1.0],
            #[cfg(test)]
            None,
        )?
    };

    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
        anyhow::bail!("Static frame sync cancelled");
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Creating static sync directory '{}'", parent.display()))?;
    }
    let img = ImageBuffer::<Rgba<u8>, _>::from_raw(dst_w, dst_h, rgba)
        .context("Constructing RGBA image for static boot frame")?;
    let tmp = out_path.with_extension(format!("png.{}.tmp", std::process::id()));
    if let Err(err) = img.save_with_format(&tmp, image::ImageFormat::Png) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("Writing static boot frame '{}'", tmp.display()));
    }
    if let Err(err) = std::fs::rename(&tmp, out_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("Replacing '{}'", out_path.display()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_builtin_shader_frame_sized(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    shader: &BuiltinShader,
    width: u32,
    height: u32,
    brightness: f32,
    visual_params: [f32; 4],
    #[cfg(test)] overlay: Option<(&super::clock::Layer, Option<&super::clock::Hud>)>,
) -> Result<Vec<u8>> {
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let unpadded_row = width * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_row = unpadded_row.div_ceil(align) * align;

    let target_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Static Sync Shader Texture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target_tex.create_view(&wgpu::TextureViewDescriptor::default());
    let readback_buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Static Sync Readback Buffer"),
        size: (padded_row * height) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("Static Sync Shader BGL"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT | wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("Static Sync Pipeline Layout"),
        bind_group_layouts: &[Some(&bgl)],
        immediate_size: 0,
    });
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(shader.id),
        source: wgpu::ShaderSource::Wgsl(shader.wgsl_source.into()),
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(shader.id),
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
        multiview_mask: None,
        cache: None,
    });

    let uniforms = ShaderUniforms {
        i_resolution: [
            width as f32,
            height as f32,
            width as f32 / height as f32,
            brightness,
        ],
        i_time_params: [4.2, 1.0 / 60.0, 240.0, 0.0],
        i_mouse: [width as f32 * 0.5, height as f32 * 0.5, 0.5, 0.5],
        i_audio_levels: visual_params,
        i_audio: [[0.0; 4]; 16],
    };
    let ubuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("Static Sync Uniform Buffer"),
        contents: bytemuck::bytes_of(&uniforms),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("Static Sync BindGroup"),
        layout: &bgl,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: ubuf.as_entire_binding(),
        }],
    });

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("Static Sync Encoder"),
    });
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Static Sync Pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target_view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bg, &[]);
        pass.draw(0..3, 0..1);
    }
    #[cfg(test)]
    if let Some((layer, hud)) = overlay {
        layer.draw(&mut encoder, &target_view, [0; 2]);
        if let Some(hud) = hud {
            hud.draw(&mut encoder, &target_view, [0; 2]);
        }
    }
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback_buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));

    let slice = readback_buf.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |res| {
        let _ = tx.send(res);
    });
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    rx.recv()
        .context("Static sync GPU readback channel closed")?
        .context("Static sync GPU readback failed")?;

    let mapped = slice
        .get_mapped_range()
        .context("Static sync mapped GPU range failed")?;
    let mut out = vec![0u8; (unpadded_row * height) as usize];
    for row in 0..height as usize {
        let s0 = row * padded_row as usize;
        let d0 = row * unpadded_row as usize;
        out[d0..d0 + unpadded_row as usize]
            .copy_from_slice(&mapped[s0..s0 + unpadded_row as usize]);
    }
    drop(mapped);
    readback_buf.unmap();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_discards_a_single_extra_column_or_row() {
        for (w, h) in [(641, 360), (640, 361)] {
            let source = vec![180; (w * h * 4) as usize];
            let result = resize_rgba_cover(&source, w, h, 640, 360);
            assert_eq!(result.len(), 640 * 360 * 4);
            assert!(result.iter().all(|&byte| byte == 180));
        }
    }

    #[test]
    fn offscreen_wgpu_renders_crisp_640x360_builtin_thumbnail() {
        assert_eq!(THUMB_WIDTH, 640);
        assert_eq!(THUMB_HEIGHT, 360);
        assert_eq!(BUILTIN_THUMB_COUNT, 1);

        let thumbs = render_builtin_shader_thumbnails_headless()
            .expect("Offscreen GPU thumbnail rendering must succeed");
        assert_eq!(thumbs.len(), BUILTIN_THUMB_COUNT);

        let bytes = thumbs
            .get("starfield_nebula")
            .expect("Missing thumbnail for starfield_nebula");
        assert_eq!(bytes.len(), (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize);
        let non_zero_rgb = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 8 || px[1] > 8 || px[2] > 8)
            .count();
        assert!(
            non_zero_rgb > 5000,
            "Expected visible cosmic nebula & stars in 640x360 thumbnail, got only {non_zero_rgb} lit pixels"
        );
    }

    #[test]
    fn image_import_and_boot_frame_respect_focal_edge() {
        use crate::config::{CustomWallpaperKind, WallpaperTuning, infer_wallpaper_kind_from_path};
        let file = std::env::temp_dir().join(format!("crop-test-{}.PNG", std::process::id()));
        let img = image::RgbaImage::from_fn(80, 40, |x, _| {
            if x < 40 { Rgba([255, 0, 0, 255]) } else { Rgba([0, 0, 255, 255]) }
        });
        img.save(&file).unwrap();
        assert_eq!(infer_wallpaper_kind_from_path(&file, false), CustomWallpaperKind::Image);
        let image = load_still(&file).unwrap();
        std::fs::remove_file(file).unwrap();
        let mut tuning = WallpaperTuning::default();
        tuning.framing.x = 1.;
        let right = compose_framed_still(&image, 40, 40, tuning);
        assert!(right.as_chunks::<4>().0.iter().all(|p| *p == [0, 0, 255, 255]));
        tuning.framing.x = 0.;
        tuning.framing.zoom = 2.5;
        let left = compose_framed_still(&image, 40, 40, tuning);
        assert!(left.as_chunks::<4>().0.iter().all(|p| *p == [255, 0, 0, 255]));
    }

    #[test]
    fn static_boot_frame_renders_valid_png_for_builtin_shader() {
        let cfg = AppConfig::default();
        let out = std::env::temp_dir().join(format!(
            "ourwallpaper_static_sync_test_{}.png",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&out);
        render_static_sync_frame_png(&cfg, crate::config::DEFAULT_WALLPAPER_ID, &out, None)
            .expect("Static boot frame PNG render must succeed");
        crate::config::validate_static_frame_path(&out)
            .expect("Rendered static boot frame must pass PNG validation");
        let meta = std::fs::metadata(&out).expect("PNG metadata");
        assert!(meta.len() > 20_000, "Expected crisp full-res PNG, got {} bytes", meta.len());
        let _ = std::fs::remove_file(&out);
    }
}

#[test]
fn image_dimensions_respect_remaining_pixel_budget() {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(4, 8).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    assert!(decode_limited(bytes.get_ref(), 32).is_ok());
    assert!(decode_limited(bytes.get_ref(), 31).is_err());
    assert!(decode_limited(b"", 32).is_err());
}
