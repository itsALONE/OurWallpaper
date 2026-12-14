use crate::config::{AppConfig, CustomWallpaperKind, MonitorLayout, VideoScaling};
use crate::engine::shaders::{FULLSCREEN_TRIANGLE_VS_WGSL, VIDEO_BLIT_WGSL, find_builtin};
use crate::engine::transpiler::{CompiledShaderProgram, transpile_shadertoy_glsl, validate_wgsl};
use crate::engine::uniforms::{ShaderUniforms, VideoUniforms};
use crate::platform::win32_desktop::{
    DesktopAttachMode, DesktopHost, MonitorDesc, WallpaperWindow, create_wallpaper_window,
    cursor_position, enumerate_monitors, virtual_desktop_rect,
};
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::time::Instant;
use wgpu::util::DeviceExt;

#[derive(Debug, Clone)]
pub enum WallpaperSource {
    Wgsl(String),
    GlslShadertoy(String),
    Video { path: String },
}

pub struct ResolvedWallpaper {
    pub id: String,
    pub source: WallpaperSource,
}

struct ShaderSurfaceState {
    compiled: CompiledShaderProgram,
    pipeline: Option<wgpu::RenderPipeline>,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct VideoSurfaceState {
    video_path: String,
    video_width: u32,
    video_height: u32,
    texture: Option<wgpu::Texture>,
    bind_group: Option<wgpu::BindGroup>,
    uniform_buffer: wgpu::Buffer,
    has_frame: bool,
}

enum SurfaceContent {
    Shader(ShaderSurfaceState),
    Video(VideoSurfaceState),
}

pub struct RenderSurface {
    pub window: Arc<WallpaperWindow>,
    pub monitor_name: String,
    pub wallpaper_id: String,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    content: SurfaceContent,
}

pub struct Renderer {
    _instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_format: wgpu::TextureFormat,
    shader_bgl: wgpu::BindGroupLayout,
    shader_pipeline_layout: wgpu::PipelineLayout,
    shared_vs_module: wgpu::ShaderModule,
    video_bgl: wgpu::BindGroupLayout,
    video_pipeline: wgpu::RenderPipeline,
    video_sampler: wgpu::Sampler,
    pub surfaces: Vec<RenderSurface>,
    pub monitors: Vec<MonitorDesc>,
    pub attach_mode: DesktopAttachMode,
    start_time: Instant,
    last_frame_time: Instant,
    frame_counter: u64,
    vram_released: bool,
}

impl Renderer {
    /// Initialize `wgpu` and create desktop-attached render surfaces for all monitors
    /// (either spanning one canvas or per-monitor canvases according to `config.monitor_layout`).
    ///
    /// Engineering choice: Try native Windows DX12-only first so we avoid loading the heavy
    /// Vulkan ICD (~120+ MB extra working set on NVIDIA/AMD), falling back to Vulkan only if
    /// no DX12 adapter is available.
    pub fn new(host: &DesktopHost, config: &AppConfig) -> Result<Self> {
        let monitors = enumerate_monitors();
        let mut windows: Vec<(Arc<WallpaperWindow>, String)> = Vec::new();

        match config.monitor_layout {
            MonitorLayout::SpanAll => {
                let vd = virtual_desktop_rect();
                let win = create_wallpaper_window(
                    host,
                    "SpanAll".to_string(),
                    vd.x,
                    vd.y,
                    vd.width,
                    vd.height,
                )?;
                windows.push((Arc::new(win), "SpanAll".to_string()));
            }
            MonitorLayout::PerMonitor => {
                for mon in &monitors {
                    let win = create_wallpaper_window(
                        host,
                        mon.device_name.clone(),
                        mon.x,
                        mon.y,
                        mon.width,
                        mon.height,
                    )?;
                    windows.push((Arc::new(win), mon.device_name.clone()));
                }
            }
        }

        if windows.is_empty() {
            bail!("No desktop monitors available to attach LumenWall surfaces");
        }

        let (instance, raw_surfaces, adapter) = init_instance_and_adapter(&windows)?;

        let info = adapter.get_info();
        log::info!(
            "Selected GPU adapter: '{}' ({:?}, backend={:?})",
            info.name,
            info.device_type,
            info.backend
        );

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("LumenWall Device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .context("Failed to create wgpu logical device")?;

        let caps = raw_surfaces[0].2.get_capabilities(&adapter);
        // Prefer non-sRGB BGRA8/RGBA8 so Shadertoy GLSL & Media Foundation video frames
        // display with true native gamma without double-gamma washout.
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .unwrap_or(caps.formats[0]);

        let present_mode = pick_present_mode(&caps.present_modes, config.fps_cap);
        let alpha_mode = caps
            .alpha_modes
            .iter()
            .copied()
            .find(|m| *m == wgpu::CompositeAlphaMode::Opaque)
            .unwrap_or(caps.alpha_modes[0]);

        let shader_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Shader Uniform BGL"),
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

        let shader_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Shader Pipeline Layout"),
                bind_group_layouts: &[Some(&shader_bgl)],
                immediate_size: 0,
            });

        let shared_vs_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("LumenWall Fullscreen Triangle VS"),
            source: wgpu::ShaderSource::Wgsl(FULLSCREEN_TRIANGLE_VS_WGSL.into()),
        });

        let video_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Video Blit BGL"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let video_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Video Blit Pipeline Layout"),
                bind_group_layouts: &[Some(&video_bgl)],
                immediate_size: 0,
            });

        let video_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Video Blit Shader"),
            source: wgpu::ShaderSource::Wgsl(VIDEO_BLIT_WGSL.into()),
        });

        let video_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Video Blit Pipeline"),
            layout: Some(&video_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &video_module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &video_module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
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

        let video_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Video Linear Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let mut renderer = Self {
            _instance: instance,
            device,
            queue,
            surface_format,
            shader_bgl,
            shader_pipeline_layout,
            shared_vs_module,
            video_bgl,
            video_pipeline,
            video_sampler,
            surfaces: Vec::new(),
            monitors,
            attach_mode: host.mode,
            start_time: Instant::now(),
            last_frame_time: Instant::now(),
            frame_counter: 0,
            vram_released: false,
        };

        for (win, name, surface) in raw_surfaces {
            let surf_config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: surface_format,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width: win.width.max(1),
                height: win.height.max(1),
                present_mode,
                desired_maximum_frame_latency: 1,
                alpha_mode,
                view_formats: vec![],
            };
            surface.configure(&renderer.device, &surf_config);

            let wp_id = config.wallpaper_for_monitor(&name).to_string();
            let resolved = resolve_wallpaper(&wp_id, config)
                .or_else(|_| resolve_wallpaper(crate::config::DEFAULT_WALLPAPER_ID, config))?;
            let content = renderer.build_surface_content(&resolved, win.width, win.height)?;

            renderer.surfaces.push(RenderSurface {
                window: win,
                monitor_name: name,
                wallpaper_id: resolved.id,
                surface,
                config: surf_config,
                content,
            });
        }

        Ok(renderer)
    }

    pub fn is_vram_released(&self) -> bool {
        self.vram_released
    }

    pub fn vram_mode_label(&self) -> &'static str {
        if self.vram_released {
            "Freed (Paused)"
        } else {
            "Active"
        }
    }

    /// Return the active video path for a surface, if it is currently playing a video wallpaper.
    pub fn surface_video_path(&self, surface_idx: usize) -> Option<&str> {
        self.surfaces.get(surface_idx).and_then(|s| match &s.content {
            SurfaceContent::Video(v) => Some(v.video_path.as_str()),
            SurfaceContent::Shader(_) => None,
        })
    }

    /// Switch the wallpaper on a specific monitor (or all monitors when `monitor == None`).
    pub fn apply_wallpaper(
        &mut self,
        monitor: Option<&str>,
        wallpaper_id: &str,
        config: &AppConfig,
    ) -> Result<()> {
        let resolved = resolve_wallpaper(wallpaper_id, config)?;
        let indices: Vec<usize> = self
            .surfaces
            .iter()
            .enumerate()
            .filter(|(_, s)| monitor.is_none_or(|m| s.monitor_name == m))
            .map(|(i, _)| i)
            .collect();

        if indices.is_empty() {
            bail!("Target monitor not found");
        }

        for idx in indices {
            let w = self.surfaces[idx].config.width;
            let h = self.surfaces[idx].config.height;
            let content = self.build_surface_content(&resolved, w, h)?;
            self.surfaces[idx].content = content;
            self.surfaces[idx].wallpaper_id = resolved.id.clone();
        }
        self.vram_released = false;
        Ok(())
    }

    /// Upload a freshly decoded BGRA video frame into the reusable `wgpu::Texture` for `surface_idx`.
    pub fn upload_video_frame(
        &mut self,
        surface_idx: usize,
        width: u32,
        height: u32,
        bgra_pixels: &[u8],
        scaling: VideoScaling,
    ) {
        if self.vram_released || width == 0 || height == 0 {
            return;
        }
        let Some(surf) = self.surfaces.get_mut(surface_idx) else {
            return;
        };
        let SurfaceContent::Video(vs) = &mut surf.content else {
            return;
        };

        let expected = (width as usize) * (height as usize) * 4;
        if bgra_pixels.len() < expected {
            return;
        }

        let need_alloc =
            vs.texture.is_none() || vs.video_width != width || vs.video_height != height;

        if need_alloc {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("LumenWall Video Frame Texture"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Video Frame BindGroup"),
                layout: &self.video_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: vs.uniform_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.video_sampler),
                    },
                ],
            });
            vs.texture = Some(texture);
            vs.bind_group = Some(bind_group);
            vs.video_width = width;
            vs.video_height = height;
        }

        if let Some(ref tex) = vs.texture {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &bgra_pixels[..expected],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            let vu = VideoUniforms {
                screen_size: [surf.config.width as f32, surf.config.height as f32],
                video_size: [width as f32, height as f32],
                scaling_mode: scaling.as_u32(),
                _pad: [0; 3],
            };
            self.queue
                .write_buffer(&vs.uniform_buffer, 0, bytemuck::bytes_of(&vu));
            vs.has_frame = true;
        }
    }

    /// Live-apply an inline Shadertoy GLSL snippet directly onto all surfaces (used by smoke tests).
    pub fn apply_inline_shadertoy(&mut self, glsl_source: &str) -> Result<usize> {
        let compiled = transpile_shadertoy_glsl(glsl_source)?;
        let wgsl_bytes = compiled.wgsl_source.len();
        for idx in 0..self.surfaces.len() {
            let content = self.create_shader_surface_state(compiled.clone())?;
            self.surfaces[idx].content = content;
            self.surfaces[idx].wallpaper_id = "inline_shadertoy".to_string();
        }
        self.vram_released = false;
        Ok(wgsl_bytes)
    }

    /// Release heavy video textures and compiled shader pipelines when entering paused state,
    /// draining the GPU queue so VRAM is genuinely freed while fullscreen apps/games run.
    pub fn release_vram_for_pause(&mut self) {
        if self.vram_released {
            return;
        }
        for surf in &mut self.surfaces {
            match &mut surf.content {
                SurfaceContent::Shader(ss) => {
                    ss.pipeline = None;
                }
                SurfaceContent::Video(vs) => {
                    vs.bind_group = None;
                    vs.texture = None;
                    vs.has_frame = false;
                }
            }
        }
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        crate::platform::win32_desktop::trim_working_set();
        self.vram_released = true;
        log::info!("VRAM resources released for low-overhead pause state");
    }

    /// Recreate shader pipelines (and let video decoder upload fresh textures) upon resume.
    pub fn resume_from_pause(&mut self) -> Result<()> {
        if !self.vram_released {
            return Ok(());
        }
        let t0 = Instant::now();
        for idx in 0..self.surfaces.len() {
            let compiled_clone = match &self.surfaces[idx].content {
                SurfaceContent::Shader(ss) if ss.pipeline.is_none() => Some(ss.compiled.clone()),
                _ => None,
            };
            if let Some(compiled) = compiled_clone {
                let pipe = self.compile_shader_pipeline(&compiled)?;
                if let SurfaceContent::Shader(ss) = &mut self.surfaces[idx].content {
                    ss.pipeline = Some(pipe);
                }
            }
        }
        self.vram_released = false;
        self.last_frame_time = Instant::now();
        log::info!(
            "Resumed GPU pipelines from VRAM pause in {:.1} ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        Ok(())
    }

    /// Render one frame across all attached desktop surfaces.
    pub fn render_frame(
        &mut self,
        audio_bands: &[f32; 64],
        bass: f32,
        mid: f32,
        high: f32,
        config: &AppConfig,
    ) -> Result<()> {
        if self.vram_released {
            return Ok(());
        }

        let now = Instant::now();
        let elapsed = now.duration_since(self.start_time).as_secs_f32();
        let dt = now
            .duration_since(self.last_frame_time)
            .as_secs_f32()
            .clamp(0.0001, 0.25);
        self.last_frame_time = now;
        self.frame_counter = self.frame_counter.wrapping_add(1);

        let global_cursor = if config.mouse_reactive {
            cursor_position()
        } else {
            None
        };

        let sens = if config.audio_reactive {
            config.audio_sensitivity
        } else {
            0.0
        };

        for surf in &mut self.surfaces {
            let frame = match surf.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(tex)
                | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
                wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                    surf.surface.configure(&self.device, &surf.config);
                    continue;
                }
                wgpu::CurrentSurfaceTexture::Timeout
                | wgpu::CurrentSurfaceTexture::Occluded
                | wgpu::CurrentSurfaceTexture::Validation => {
                    continue;
                }
            };

            let view = frame
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());

            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("LumenWall Frame Encoder"),
                });

            match &mut surf.content {
                SurfaceContent::Shader(ss) => {
                    let w = surf.config.width.max(1) as f32;
                    let h = surf.config.height.max(1) as f32;
                    let (mx, my, nx, ny) = if let Some((cx, cy)) = global_cursor {
                        let lx = (cx - surf.window.screen_x) as f32;
                        let ly_top = (cy - surf.window.screen_y) as f32;
                        let ly_bot = h - ly_top;
                        (
                            lx.clamp(0.0, w),
                            ly_bot.clamp(0.0, h),
                            (lx / w).clamp(0.0, 1.0),
                            (ly_bot / h).clamp(0.0, 1.0),
                        )
                    } else {
                        (w * 0.5, h * 0.5, 0.5, 0.5)
                    };

                    let mut uniforms = ShaderUniforms {
                        i_resolution: [w, h, w / h, 0.0],
                        i_time_params: [elapsed, dt, self.frame_counter as f32, sens],
                        i_mouse: [mx, my, nx, ny],
                        i_audio_levels: [0.0; 4],
                        i_audio: [[0.0; 4]; 16],
                    };
                    if config.audio_reactive {
                        uniforms.set_audio_bands(audio_bands, bass, mid, high);
                    }
                    self.queue
                        .write_buffer(&ss.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));

                    if let Some(ref pipeline) = ss.pipeline {
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("LumenWall Shader Pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color {
                                        r: 0.015,
                                        g: 0.018,
                                        b: 0.030,
                                        a: 1.0,
                                    }),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            occlusion_query_set: None,
                            timestamp_writes: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(pipeline);
                        pass.set_bind_group(0, &ss.bind_group, &[]);
                        pass.draw(0..3, 0..1);
                    }
                }
                SurfaceContent::Video(vs) => {
                    let vu = VideoUniforms {
                        screen_size: [surf.config.width as f32, surf.config.height as f32],
                        video_size: [
                            vs.video_width.max(1) as f32,
                            vs.video_height.max(1) as f32,
                        ],
                        scaling_mode: config.video_scaling.as_u32(),
                        _pad: [0; 3],
                    };
                    self.queue
                        .write_buffer(&vs.uniform_buffer, 0, bytemuck::bytes_of(&vu));

                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("LumenWall Video Pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: 0.015,
                                    g: 0.018,
                                    b: 0.025,
                                    a: 1.0,
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        occlusion_query_set: None,
                        timestamp_writes: None,
                        multiview_mask: None,
                    });

                    if vs.has_frame
                        && let Some(ref bg) = vs.bind_group
                    {
                        pass.set_pipeline(&self.video_pipeline);
                        pass.set_bind_group(0, bg, &[]);
                        pass.draw(0..3, 0..1);
                    }
                }
            }

            self.queue.submit(Some(encoder.finish()));
            self.queue.present(frame);
        }

        Ok(())
    }

    fn build_surface_content(
        &self,
        resolved: &ResolvedWallpaper,
        width: u32,
        height: u32,
    ) -> Result<SurfaceContent> {
        match &resolved.source {
            WallpaperSource::Wgsl(src) => {
                let compiled = validate_wgsl(src)?;
                self.create_shader_surface_state(compiled)
            }
            WallpaperSource::GlslShadertoy(src) => {
                let compiled = transpile_shadertoy_glsl(src)?;
                self.create_shader_surface_state(compiled)
            }
            WallpaperSource::Video { path } => {
                let vu = VideoUniforms {
                    screen_size: [width.max(1) as f32, height.max(1) as f32],
                    video_size: [1920.0, 1080.0],
                    scaling_mode: 0,
                    _pad: [0; 3],
                };
                let uniform_buffer =
                    self.device
                        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("Video Uniform Buffer"),
                            contents: bytemuck::bytes_of(&vu),
                            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        });
                Ok(SurfaceContent::Video(VideoSurfaceState {
                    video_path: path.clone(),
                    video_width: 0,
                    video_height: 0,
                    texture: None,
                    bind_group: None,
                    uniform_buffer,
                    has_frame: false,
                }))
            }
        }
    }

    fn create_shader_surface_state(
        &self,
        compiled: CompiledShaderProgram,
    ) -> Result<SurfaceContent> {
        let pipeline = self.compile_shader_pipeline(&compiled)?;
        let init_uniforms = ShaderUniforms::default();
        let uniform_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Shader Uniform Buffer"),
                contents: bytemuck::bytes_of(&init_uniforms),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Shader Uniform BindGroup"),
            layout: &self.shader_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        Ok(SurfaceContent::Shader(ShaderSurfaceState {
            compiled,
            pipeline: Some(pipeline),
            uniform_buffer,
            bind_group,
        }))
    }

    fn compile_shader_pipeline(
        &self,
        compiled: &CompiledShaderProgram,
    ) -> Result<wgpu::RenderPipeline> {
        let frag_module = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("LumenWall Wallpaper Shader"),
                source: wgpu::ShaderSource::Wgsl(compiled.wgsl_source.as_str().into()),
            });

        let (vs_module, vs_entry) = match &compiled.vertex_entry {
            Some(entry) => (&frag_module, entry.as_str()),
            None => (&self.shared_vs_module, "vs_main"),
        };

        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("LumenWall Shader Pipeline"),
                layout: Some(&self.shader_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: vs_module,
                    entry_point: Some(vs_entry),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &frag_module,
                    entry_point: Some(compiled.fragment_entry.as_str()),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: self.surface_format,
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

        Ok(pipeline)
    }
}

fn init_instance_and_adapter(
    windows: &[(Arc<WallpaperWindow>, String)],
) -> Result<(
    wgpu::Instance,
    Vec<(Arc<WallpaperWindow>, String, wgpu::Surface<'static>)>,
    wgpu::Adapter,
)> {
    let mut last_err = None;
    for backend in [wgpu::Backends::DX12, wgpu::Backends::VULKAN] {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = backend;
        desc.flags = wgpu::InstanceFlags::empty();
        // Use FXC shader compiler for DX12 if available to avoid loading heavy external dxcompiler.dll (~30MB).
        desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        let instance = wgpu::Instance::new(desc);

        let mut surfaces = Vec::with_capacity(windows.len());
        let mut ok = true;
        for (win, name) in windows {
            match instance.create_surface(Arc::clone(win)) {
                Ok(s) => surfaces.push((Arc::clone(win), name.clone(), s)),
                Err(err) => {
                    last_err = Some(anyhow::anyhow!(
                        "Surface creation failed on {backend:?} for '{name}': {err}"
                    ));
                    ok = false;
                    break;
                }
            }
        }
        if !ok || surfaces.is_empty() {
            continue;
        }

        let adapter_res = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surfaces[0].2),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .or_else(|_| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::None,
                compatible_surface: Some(&surfaces[0].2),
                force_fallback_adapter: false,
                ..Default::default()
            }))
        });

        match adapter_res {
            Ok(adapter) => return Ok((instance, surfaces, adapter)),
            Err(err) => {
                last_err = Some(anyhow::anyhow!(
                    "No compatible adapter found on {backend:?}: {err}"
                ));
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No compatible DX12 or Vulkan GPU adapter found")))
}

fn pick_present_mode(modes: &[wgpu::PresentMode], fps_cap: u32) -> wgpu::PresentMode {
    if fps_cap == 0 || fps_cap > 60 {
        if modes.contains(&wgpu::PresentMode::Mailbox) {
            return wgpu::PresentMode::Mailbox;
        }
        if modes.contains(&wgpu::PresentMode::Immediate) {
            return wgpu::PresentMode::Immediate;
        }
    }
    if modes.contains(&wgpu::PresentMode::Fifo) {
        wgpu::PresentMode::Fifo
    } else {
        modes[0]
    }
}

/// Resolve a wallpaper ID to either one of the 5 built-in showcase shaders or a custom user entry.
pub fn resolve_wallpaper(id: &str, config: &AppConfig) -> Result<ResolvedWallpaper> {
    if let Some(builtin) = find_builtin(id) {
        return Ok(ResolvedWallpaper {
            id: builtin.id.to_string(),
            source: WallpaperSource::Wgsl(builtin.wgsl_source.to_string()),
        });
    }

    if let Some(custom) = config.custom_wallpapers.iter().find(|w| w.id == id) {
        match custom.kind {
            CustomWallpaperKind::WgslShader => {
                let src = std::fs::read_to_string(&custom.path).with_context(|| {
                    format!("Failed to read custom WGSL shader '{}'", custom.path)
                })?;
                return Ok(ResolvedWallpaper {
                    id: custom.id.clone(),
                    source: WallpaperSource::Wgsl(src),
                });
            }
            CustomWallpaperKind::GlslShadertoy => {
                let src = std::fs::read_to_string(&custom.path).with_context(|| {
                    format!("Failed to read custom GLSL shader '{}'", custom.path)
                })?;
                return Ok(ResolvedWallpaper {
                    id: custom.id.clone(),
                    source: WallpaperSource::GlslShadertoy(src),
                });
            }
            CustomWallpaperKind::Video => {
                return Ok(ResolvedWallpaper {
                    id: custom.id.clone(),
                    source: WallpaperSource::Video {
                        path: custom.path.clone(),
                    },
                });
            }
        }
    }

    bail!("Unknown wallpaper ID '{id}'")
}
