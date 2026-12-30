//! One switch-time snapshot. No swapchain readback and no persistent history texture.
use std::time::{Duration, Instant};
use wgpu::*;

pub(super) fn pipeline(device: &Device, format: TextureFormat) -> RenderPipeline {
    let shader = device.create_shader_module(ShaderModuleDescriptor {
        label: Some("Wallpaper dissolve"),
        source: ShaderSource::Wgsl(include_str!("shaders/fade.wgsl").into()),
    });
    device.create_render_pipeline(&RenderPipelineDescriptor {
        label: Some("Wallpaper dissolve"),
        layout: None,
        vertex: VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(ColorTargetState {
                format,
                blend: Some(BlendState::ALPHA_BLENDING),
                write_mask: ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

pub(super) struct Snapshot {
    texture: Texture,
    bind: BindGroup,
    progress: Buffer,
    duration: Duration,
    blur_dissolve: bool,
    created: Instant,
    started: Option<Instant>,
}
impl Snapshot {
    pub fn new(
        device: &Device,
        pipeline: &RenderPipeline,
        format: TextureFormat,
        width: u32,
        height: u32,
        ms: u64,
        blur_dissolve: bool,
    ) -> Self {
        let texture = device.create_texture(&TextureDescriptor {
            label: Some("Previous wallpaper"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let progress = device.create_buffer(&BufferDescriptor {
            label: None,
            size: 16,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind = device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(
                        &texture.create_view(&Default::default()),
                    ),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: progress.as_entire_binding(),
                },
            ],
        });
        Self {
            texture,
            bind,
            progress,
            duration: Duration::from_millis(ms),
            blur_dissolve,
            created: Instant::now(),
            started: None,
        }
    }
    pub fn view(&self) -> TextureView {
        self.texture.create_view(&Default::default())
    }
    pub fn expired(&self, now: Instant) -> bool {
        self.started.map_or_else(
            || now.saturating_duration_since(self.created) >= Duration::from_secs(8),
            |s| now.saturating_duration_since(s) >= self.duration,
        )
    }
    pub fn draw(
        &self,
        pipeline: &RenderPipeline,
        encoder: &mut CommandEncoder,
        view: &TextureView,
    ) {
        let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: Some("Composite previous wallpaper"),
            color_attachments: &[Some(RenderPassColorAttachment {
                view,
                resolve_target: None,
                depth_slice: None,
                ops: Operations {
                    load: LoadOp::Load,
                    store: StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &self.bind, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[derive(Default)]
pub(super) struct Fade(Option<Snapshot>);
impl Fade {
    pub fn replace(&mut self, frame: Snapshot) {
        self.0 = Some(frame)
    }
    pub fn clear(&mut self) -> bool {
        self.0.take().is_some()
    }
    pub fn current(&self) -> Option<&Snapshot> {
        self.0.as_ref()
    }
    pub fn expire(&mut self, now: Instant) -> bool {
        self.0.as_ref().is_some_and(|f| f.expired(now)) && self.clear()
    }
    pub fn running(&self) -> bool {
        self.0.as_ref().is_some_and(|f| f.started.is_some())
    }
    pub fn composite(
        &mut self,
        queue: &Queue,
        pipeline: &RenderPipeline,
        encoder: &mut CommandEncoder,
        view: &TextureView,
        now: Instant,
    ) {
        if let Some(s) = &mut self.0 {
            let start = *s.started.get_or_insert(now);
            let amount =
                now.saturating_duration_since(start).as_secs_f32() / s.duration.as_secs_f32();
            let uniform = [amount, if s.blur_dissolve { 1.0 } else { 0.0 }, 0.0, 0.0];
            queue.write_buffer(&s.progress, 0, bytemuck::cast_slice(&uniform));
            s.draw(pipeline, encoder, view);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::thumbnail::{readback_texture_rgba, with_test_device};
    fn fill(encoder: &mut CommandEncoder, view: &TextureView, color: Color) {
        let _pass = encoder.begin_render_pass(&RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(RenderPassColorAttachment {
                view,
                resolve_target: None,
                depth_slice: None,
                ops: Operations {
                    load: LoadOp::Clear(color),
                    store: StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
    #[test]
    fn shader_eases_and_releases_snapshot_including_stalled_decode() {
        with_test_device(|d, q| {
            let format = TextureFormat::Rgba8Unorm;
            let pipe = pipeline(d, format);
            let mut fade = Fade::default();
            let old = Snapshot::new(d, &pipe, format, 4, 4, 800, false);
            let mut encoder = d.create_command_encoder(&Default::default());
            fill(&mut encoder, &old.view(), Color::RED);
            q.submit(Some(encoder.finish()));
            fade.replace(old);
            let tex = d.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d {
                    width: 4,
                    height: 4,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let v = tex.create_view(&Default::default());
            let buf = d.create_buffer(&BufferDescriptor {
                label: None,
                size: 1024,
                usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let t = Instant::now() + Duration::from_secs(1);
            for (ms, red) in [(0, 255_u8), (200, 215), (400, 128), (600, 40), (800, 0)] {
                let now = t + Duration::from_millis(ms);
                let mut enc = d.create_command_encoder(&Default::default());
                fill(&mut enc, &v, Color::BLUE);
                assert_eq!(fade.expire(now), ms == 800);
                fade.composite(q, &pipe, &mut enc, &v, now);
                let image = readback_texture_rgba(d, q, enc, &tex, &buf, 16, 256).unwrap();
                assert!(image[0].abs_diff(red) <= 1 && image[2].abs_diff(255 - red) <= 1);
            }
            assert!(fade.current().is_none());
            fade.replace(Snapshot::new(d, &pipe, format, 4, 4, 800, false));
            assert!(fade.expire(Instant::now() + Duration::from_secs(9)));
            fade.replace(Snapshot::new(d, &pipe, format, 4, 4, 400, true));
            assert!(fade.clear());
            assert!(fade.current().is_none());
        });
    }

    #[test]
    fn blur_dissolve_mode_blends_smoothly_to_incoming_frame() {
        with_test_device(|d, q| {
            let format = TextureFormat::Rgba8Unorm;
            let pipe = pipeline(d, format);
            let mut fade = Fade::default();
            let old = Snapshot::new(d, &pipe, format, 8, 8, 800, true);
            let mut encoder = d.create_command_encoder(&Default::default());
            fill(&mut encoder, &old.view(), Color::GREEN);
            q.submit(Some(encoder.finish()));
            fade.replace(old);

            let tex = d.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d { width: 8, height: 8, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let v = tex.create_view(&Default::default());
            let buf = d.create_buffer(&BufferDescriptor {
                label: None,
                size: 2048,
                usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let t = Instant::now() + Duration::from_secs(1);
            let mut enc = d.create_command_encoder(&Default::default());
            fill(&mut enc, &v, Color::BLUE);
            fade.composite(q, &pipe, &mut enc, &v, t);
            let start_px = readback_texture_rgba(d, q, enc, &tex, &buf, 32, 256).unwrap();
            assert!(start_px[1] >= 250 && start_px[2] <= 5);

            let mut enc2 = d.create_command_encoder(&Default::default());
            fill(&mut enc2, &v, Color::BLUE);
            fade.composite(q, &pipe, &mut enc2, &v, t + Duration::from_millis(400));
            let mid_px = readback_texture_rgba(d, q, enc2, &tex, &buf, 32, 256).unwrap();
            assert!(mid_px[1].abs_diff(128) <= 2 && mid_px[2].abs_diff(127) <= 2);
        });
    }
}
