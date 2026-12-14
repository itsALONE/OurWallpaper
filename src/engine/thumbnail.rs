use crate::engine::scene3d::{
    GpuParallaxSceneState, GpuScene3DState, ParallaxPipelines, Scene3DPipelines, Scene3DSource,
};
use crate::engine::shaders::{BUILTIN_SHADERS, BuiltinShader};
use crate::engine::uniforms::ShaderUniforms;
use crate::engine::video::extract_first_frame_bgra;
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

/// Stream offscreen `240x135` RGBA snapshots one by one to a callback (ideal for async UI background threads).
pub fn render_builtin_shader_thumbnails_streaming<F>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    mut on_ready: F,
) -> Result<()>
where
    F: FnMut(String, Vec<u8>),
{
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let unpadded_row = THUMB_WIDTH * 4; // 960 bytes
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT; // 256 bytes
    let padded_row = unpadded_row.div_ceil(align) * align; // 1024 bytes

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

fn create_headless_thumb_device() -> Result<(wgpu::Device, wgpu::Queue)> {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::DX12 | wgpu::Backends::VULKAN;
    desc.flags = wgpu::InstanceFlags::empty();
    desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    let instance = wgpu::Instance::new(desc);

    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .context("No GPU adapter available for offscreen thumbnails")?;

    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("OurWallpaper Thumbnail Device"),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .context("Failed to create headless wgpu device for thumbnails")?;

    Ok((device, queue))
}

/// Fallback helper that creates a temporary headless `wgpu` device if no shared device is available.
pub fn render_builtin_shader_thumbnails_headless() -> Result<HashMap<String, Vec<u8>>> {
    let (device, queue) = create_headless_thumb_device()?;
    render_builtin_shader_thumbnails(&device, &queue)
}

/// Render an offscreen `240x135` `wgpu` 3D preview thumbnail of any imported `.glb` or `.gltf` model.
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
    let (device, queue) = create_headless_thumb_device()?;
    render_3d_model_thumbnail_rgba(&device, &queue, model_path)
}

/// Render an offscreen `240x135` `wgpu` preview thumbnail of a 2.5D/3D Multi-Layer Parallax Scene.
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
    let (device, queue) = create_headless_thumb_device()?;
    render_parallax_thumbnail_rgba(&device, &queue, manifest_path)
}

/// Load a `240x135` preview thumbnail for a `3D Web` (`index.html`) wallpaper:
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
                && let Ok(img) = image::open(&p)
            {
                let rgba = img.to_rgba8();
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

fn readback_texture_rgba(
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
                rows_per_image: Some(THUMB_HEIGHT),
            },
        },
        wgpu::Extent3d {
            width: THUMB_WIDTH,
            height: THUMB_HEIGHT,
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
    let mut rgba = Vec::with_capacity((unpadded_row * THUMB_HEIGHT) as usize);
    for y in 0..THUMB_HEIGHT as usize {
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

    // Populate visually appealing uniform inputs so audio/mouse-reactive shaders showcase nicely.
    let mut bands = [0.0f32; 64];
    for (i, b) in bands.iter_mut().enumerate() {
        let x = i as f32 / 64.0;
        *b = ((x * 9.0 + 0.8).sin().abs() * (1.0 - x * 0.55) * 0.55).clamp(0.0, 1.0);
    }
    let mut uniforms = ShaderUniforms {
        i_resolution: [
            THUMB_WIDTH as f32,
            THUMB_HEIGHT as f32,
            THUMB_WIDTH as f32 / THUMB_HEIGHT as f32,
            1.0,
        ],
        i_time_params: [shader.preview_time, 1.0 / 60.0, 240.0, 1.0],
        i_mouse: [
            THUMB_WIDTH as f32 * 0.62,
            THUMB_HEIGHT as f32 * 0.54,
            0.62,
            0.54,
        ],
        i_audio_levels: [0.0; 4],
        i_audio: [[0.0; 4]; 16],
    };
    uniforms.set_audio_bands(&bands, 0.42, 0.30, 0.22);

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
                rows_per_image: Some(THUMB_HEIGHT),
            },
        },
        wgpu::Extent3d {
            width: THUMB_WIDTH,
            height: THUMB_HEIGHT,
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
    let mut rgba = Vec::with_capacity((unpadded_row * THUMB_HEIGHT) as usize);
    for y in 0..THUMB_HEIGHT as usize {
        let start = y * padded_row as usize;
        let end = start + unpadded_row as usize;
        rgba.extend_from_slice(&mapped[start..end]);
    }
    drop(mapped);
    readback_buf.unmap();

    Ok(rgba)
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
    if src_w == 0
        || src_h == 0
        || dst_w == 0
        || dst_h == 0
        || src_rgba.len() < (src_w as usize) * (src_h as usize) * 4
    {
        return vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    }

    let Some(img) = ImageBuffer::<Rgba<u8>, _>::from_raw(
        src_w,
        src_h,
        src_rgba[..(src_w as usize) * (src_h as usize) * 4].to_vec(),
    ) else {
        return vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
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

    if crop_x == 0 && crop_y == 0 && crop_w == dst_w && crop_h == dst_h {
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
    let px_count = (src_w as usize) * (src_h as usize);
    if px_count == 0 || src_bgra.len() < px_count * 4 {
        return vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    }
    let mut rgba = vec![0u8; px_count * 4];
    for (src_px, dst_px) in src_bgra[..px_count * 4]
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
