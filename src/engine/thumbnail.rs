use crate::engine::shaders::{BUILTIN_SHADERS, BuiltinShader};
use crate::engine::uniforms::ShaderUniforms;
use crate::engine::video::extract_first_frame_bgra;
use anyhow::{Context, Result};
use std::collections::HashMap;
use wgpu::util::DeviceExt;

pub const THUMB_WIDTH: u32 = 240;
pub const THUMB_HEIGHT: u32 = 135;

/// Render real offscreen `240x135` RGBA snapshots of all 5 built-in WGSL showcase shaders
/// using the provided `wgpu` device & queue (zero extra GPU devices created when shared with eframe).
pub fn render_builtin_shader_thumbnails(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Result<HashMap<String, Vec<u8>>> {
    let mut results = HashMap::with_capacity(BUILTIN_SHADERS.len());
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

/// Fallback helper that creates a temporary headless `wgpu` device if no shared device is available.
pub fn render_builtin_shader_thumbnails_headless() -> Result<HashMap<String, Vec<u8>>> {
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
    .context("No GPU adapter available for offscreen shader thumbnails")?;

    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("OurWallpaper Thumbnail Device"),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .context("Failed to create headless wgpu device for thumbnails")?;

    render_builtin_shader_thumbnails(&device, &queue)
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

/// Extract a real first-frame thumbnail from a local or YouTube-downloaded video file
/// and center-crop/downsample it to crisp `240x135` RGBA pixels.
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

/// Center-crop ("cover") and bilinearly downsample BGRA pixels to tightly packed RGBA.
fn resize_bgra_cover_to_rgba(
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return out;
    }

    let src_aspect = src_w as f32 / src_h as f32;
    let dst_aspect = dst_w as f32 / dst_h as f32;

    let (crop_x, crop_y, crop_w, crop_h) = if src_aspect > dst_aspect {
        let cw = src_h as f32 * dst_aspect;
        ((src_w as f32 - cw) * 0.5, 0.0, cw, src_h as f32)
    } else {
        let ch = src_w as f32 / dst_aspect;
        (0.0, (src_h as f32 - ch) * 0.5, src_w as f32, ch)
    };

    let sw = src_w as usize;
    let sh = src_h as usize;

    for dy in 0..dst_h as usize {
        let sy_f = crop_y + ((dy as f32 + 0.5) / dst_h as f32) * crop_h - 0.5;
        let y0 = (sy_f.floor() as isize).clamp(0, sh as isize - 1) as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = (sy_f - y0 as f32).clamp(0.0, 1.0);

        for dx in 0..dst_w as usize {
            let sx_f = crop_x + ((dx as f32 + 0.5) / dst_w as f32) * crop_w - 0.5;
            let x0 = (sx_f.floor() as isize).clamp(0, sw as isize - 1) as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = (sx_f - x0 as f32).clamp(0.0, 1.0);

            let i00 = (y0 * sw + x0) * 4;
            let i10 = (y0 * sw + x1) * 4;
            let i01 = (y1 * sw + x0) * 4;
            let i11 = (y1 * sw + x1) * 4;

            let sample_ch = |ch: usize| -> u8 {
                let c00 = src_bgra[i00 + ch] as f32;
                let c10 = src_bgra[i10 + ch] as f32;
                let c01 = src_bgra[i01 + ch] as f32;
                let c11 = src_bgra[i11 + ch] as f32;
                let top = c00 + (c10 - c00) * fx;
                let bot = c01 + (c11 - c01) * fx;
                (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8
            };

            let dst_i = (dy * dst_w as usize + dx) * 4;
            // Swizzle BGRA -> RGBA with opaque alpha
            out[dst_i] = sample_ch(2);
            out[dst_i + 1] = sample_ch(1);
            out[dst_i + 2] = sample_ch(0);
            out[dst_i + 3] = 255;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offscreen_wgpu_renders_all_five_builtin_thumbnails() {
        let thumbs = render_builtin_shader_thumbnails_headless()
            .expect("Offscreen GPU thumbnail rendering must succeed");
        assert_eq!(thumbs.len(), 5);
        for shader in BUILTIN_SHADERS {
            let bytes = thumbs
                .get(shader.id)
                .unwrap_or_else(|| panic!("Missing thumbnail for {}", shader.id));
            assert_eq!(bytes.len(), (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize);
            // Verify the rendered snapshot is genuinely non-black
            let non_zero_rgb = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] > 8 || px[1] > 8 || px[2] > 8)
                .count();
            assert!(
                non_zero_rgb > 1000,
                "Expected visible rendered content in thumbnail for {}, got only {} lit pixels",
                shader.id,
                non_zero_rgb
            );
        }

        // Verify aurora_veil has smooth vertical transitions across the sky (no abrupt horizontal seam).
        let aurora = thumbs.get("aurora_veil").expect("aurora_veil thumb");
        let w = THUMB_WIDTH as usize;
        let row_luma = |y: usize| -> f32 {
            let mut sum = 0.0f32;
            for x in 0..w {
                let i = (y * w + x) * 4;
                sum += 0.299 * aurora[i] as f32
                    + 0.587 * aurora[i + 1] as f32
                    + 0.114 * aurora[i + 2] as f32;
            }
            sum / w as f32
        };

        let mut max_sky_row_delta = 0.0f32;
        for y in 12..(THUMB_HEIGHT as usize - 28) {
            let delta = (row_luma(y) - row_luma(y - 1)).abs();
            if delta > max_sky_row_delta {
                max_sky_row_delta = delta;
            }
        }
        assert!(
            max_sky_row_delta < 12.0,
            "Detected sharp horizontal seam in aurora_veil sky (max row luma jump = {max_sky_row_delta:.2})"
        );
    }
}
