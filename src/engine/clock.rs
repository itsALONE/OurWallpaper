//! Native clock. All coordinates are physical pixels in one monitor's surface.
use crate::platform::win32_desktop::MonitorDesc;
use ab_glyph::{Font, FontRef, ScaleFont, VariableFont, point};
use serde::{Deserialize, Serialize};
use windows::Win32::{
    Foundation::{POINT, SYSTEMTIME},
    Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint},
    System::SystemInformation::GetLocalTime,
    UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    #[default]
    Mond,
    Minimal,
    Digital,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Position {
    #[default]
    Top,
    Center,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClockConfig {
    pub enabled: bool,
    pub style: Style,
    pub twelve_hour: bool,
    pub seconds: bool,
    pub all_displays: bool,
    pub position: Position,
    /// Percentage of each display's width or height, in tenths of a percent.
    pub offset_x: i16,
    pub offset_y: i16,
    pub scale: i16,
    pub opacity: i16,
    pub color: [u8; 3],
    pub shadow: bool,
}

impl Default for ClockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            style: Style::Mond,
            twelve_hour: false,
            seconds: false,
            all_displays: false,
            position: Position::Top,
            offset_x: 0,
            offset_y: 0,
            scale: 100,
            opacity: 100,
            color: [255; 3],
            shadow: true,
        }
    }
}

impl ClockConfig {
    pub(crate) fn placement(self, [w, h]: [u32; 2], tile: [u32; 2]) -> [u32; 2] {
        Bounds { x: 0, y: 0, w, h }.place(tile, self)
    }

    pub fn sanitize(&mut self) -> bool {
        let before = *self;
        self.offset_x = self.offset_x.clamp(-500, 500);
        self.offset_y = self.offset_y.clamp(-1000, 1000);
        self.scale = self.scale.clamp(50, 200);
        self.opacity = self.opacity.clamp(10, 100);
        before != *self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    year: u16,
    month: u16,
    weekday: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
}

impl Stamp {
    fn new(t: SYSTEMTIME, seconds: bool) -> Self {
        Self {
            year: t.wYear,
            month: t.wMonth,
            weekday: t.wDayOfWeek,
            day: t.wDay,
            hour: t.wHour,
            minute: t.wMinute,
            second: if seconds { t.wSecond } else { 0 },
        }
    }
    pub(crate) fn now(seconds: bool) -> Self {
        // SAFETY: GetLocalTime returns the current local civil time by value.
        Self::new(unsafe { GetLocalTime() }, seconds)
    }

    fn lines(self, c: ClockConfig) -> [String; 3] {
        const DAYS: [&str; 7] = [
            "SUNDAY",
            "MONDAY",
            "TUESDAY",
            "WEDNESDAY",
            "THURSDAY",
            "FRIDAY",
            "SATURDAY",
        ];
        const MONTHS: [&str; 12] = [
            "JANUARY",
            "FEBRUARY",
            "MARCH",
            "APRIL",
            "MAY",
            "JUNE",
            "JULY",
            "AUGUST",
            "SEPTEMBER",
            "OCTOBER",
            "NOVEMBER",
            "DECEMBER",
        ];
        let day = DAYS[usize::from(self.weekday % 7)];
        let month = MONTHS[usize::from(self.month.clamp(1, 12) - 1)];
        let hour = if c.twelve_hour {
            (self.hour + 11) % 12 + 1
        } else {
            self.hour
        };
        let mut time = format!("{hour:02}:{:02}", self.minute);
        if c.seconds {
            time.push_str(&format!(":{:02}", self.second));
        }
        if c.twelve_hour {
            time.push_str(if self.hour < 12 { " AM" } else { " PM" });
        }
        let date = format!("{} {month}, {}", self.day, self.year);
        match c.style {
            // Letter spacing is applied in physical pixels, never by stretching glyphs.
            Style::Mond => [day.into(), format!("{date}."), format!("- {time} -")],
            Style::Minimal => [
                time,
                format!("{day}  /  {} {month}", self.day),
                String::new(),
            ],
            Style::Digital => [time, date, String::new()],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

// One physical pixel per step. No clock repaint timer or texture invalidation.
pub(super) fn pixel_shift(seconds: u64) -> [i32; 2] {
    const PATH: [[i32; 2]; 8] = [
        [-1,-1], [0,-1], [1,-1], [1,0], [1,1], [0,1], [-1,1], [-1,0],
    ];
    PATH[((seconds / 180) % 8) as usize]
}

impl Bounds {
    fn shifted(self, [x, y]: [u32; 2], [w, h]: [u32; 2], [dx, dy]: [i32; 2]) -> [u32; 2] {
        [
            x.saturating_add_signed(dx).clamp(self.x, self.x.saturating_add(self.w.saturating_sub(w))),
            y.saturating_add_signed(dy).clamp(self.y, self.y.saturating_add(self.h.saturating_sub(h))),
        ]
    }

    fn place(self, size: [u32; 2], cfg: ClockConfig) -> [u32; 2] {
        let dx = self.w.saturating_sub(size[0]);
        let dy = self.h.saturating_sub(size[1]);
        let anchor = match cfg.position {
            Position::Top => 0.14,
            Position::Center => 0.50,
            Position::Bottom => 0.86,
        };
        let x = dx as f32 * 0.5 + self.w as f32 * cfg.offset_x as f32 / 1000.;
        let y = dy as f32 * anchor + self.h as f32 * cfg.offset_y as f32 / 1000.;
        [
            self.x + x.round().clamp(0., dx as f32) as u32,
            self.y + y.round().clamp(0., dy as f32) as u32,
        ]
    }
}

pub(crate) struct Bitmap {
    pub size: [u32; 2],
    pub pixels: Vec<u8>,
}

struct Line {
    glyphs: Vec<ab_glyph::OutlinedGlyph>,
    left: i32,
    top: i32,
    width: usize,
    height: usize,
}

fn shape(text: &str, display: bool, weight: f32, em: f32, tracking: f32) -> Line {
    let bytes: &[u8] = if display {
        include_bytes!("../../assets/fonts/Orbitron.ttf")
    } else {
        include_bytes!("../../assets/fonts/Outfit.ttf")
    };
    let mut font = FontRef::try_from_slice(bytes).expect("validated bundled clock font");
    font.set_variation(b"wght", weight);
    let scaled = font.as_scaled(em * font.height_unscaled() / font.units_per_em().unwrap_or(1000.));
    let mut glyphs = Vec::with_capacity(text.len());
    let mut cursor = 0.;
    let (mut left, mut top, mut right, mut bottom) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    let tabular = text.contains([':', '%', '/']);
    let digit_width = (b'0'..=b'9')
        .map(|d| scaled.h_advance(scaled.glyph_id(d as char)))
        .fold(0_f32, f32::max);
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        let advance = scaled.h_advance(id);
        let width = if tabular && ch.is_ascii_digit() {
            digit_width
        } else {
            advance
        };
        let x = cursor + (width - advance) / 2.;
        if let Some(g) =
            scaled.outline_glyph(id.with_scale_and_position(scaled.scale(), point(x, 0.)))
        {
            let r = g.px_bounds();
            left = left.min(r.min.x as i32);
            right = right.max(r.max.x as i32);
            top = top.min(r.min.y as i32);
            bottom = bottom.max(r.max.y as i32);
            glyphs.push(g);
        }
        cursor += width + tracking;
    }
    if tabular {
        // Fixed digit cells prevent the hours and date from shifting as the seconds tick.
        // Include the full vertical digit envelope even when the current digits are narrow.
        for digit in '0'..='9' {
            let Some(g) = scaled.outline_glyph(scaled.scaled_glyph(digit)) else {
                continue;
            };
            let bounds = g.px_bounds();
            top = top.min(bounds.min.y.floor() as i32);
            bottom = bottom.max(bounds.max.y.ceil() as i32);
        }
        left = left.min(0);
        right = right.max((cursor - tracking).ceil() as i32);
    }
    Line {
        glyphs,
        left,
        top,
        width: right.saturating_sub(left).max(0) as usize,
        height: bottom.saturating_sub(top).max(0) as usize,
    }
}

fn shadow_mask(alpha: &[u8], w: usize, h: usize, r: usize) -> Vec<u8> {
    // Two separable box filters give a soft edge with work linear in the tile area.
    let mut a = alpha.to_vec();
    let mut b = vec![0; a.len()];
    for _ in 0..2 {
        for (width, height) in [(w, h), (h, w)] {
            for y in 0..height {
                let row = &a[y * width..(y + 1) * width];
                let mut sum: u32 = row.iter().take(r).map(|&v| u32::from(v)).sum();
                for x in 0..width {
                    if x + r < width {
                        sum += u32::from(row[x + r]);
                    }
                    if x > r {
                        sum -= u32::from(row[x - r - 1]);
                    }
                    b[x * height + y] = (sum / (2 * r + 1) as u32) as u8;
                }
            }
            std::mem::swap(&mut a, &mut b);
        }
    }
    a
}

pub(crate) fn rasterize(
    cfg: ClockConfig,
    time: Stamp,
    viewport: [u32; 2],
    dpi: u32,
) -> Option<Bitmap> {
    raster_lines(cfg, viewport, dpi, time.lines(cfg), false)
}

pub(crate) fn stats_bitmap(
    cfg: ClockConfig,
    stats: super::stats::Stats,
    text: String,
    viewport: [u32; 2],
    dpi: u32,
) -> Option<Bitmap> {
    let style = ClockConfig {
        scale: stats.scale,
        opacity: stats.opacity,
        color: if stats.sync_color {
            cfg.color
        } else {
            stats.color
        },
        shadow: stats.shadow,
        ..cfg
    };
    raster_lines(
        style,
        viewport,
        dpi,
        [text, String::new(), String::new()],
        true,
    )
}

fn raster_lines(
    cfg: ClockConfig,
    viewport: [u32; 2],
    dpi: u32,
    text: [String; 3],
    hud: bool,
) -> Option<Bitmap> {
    let [width, height] = viewport;
    if width < 48 || height < 32 {
        return None;
    }
    // Nominal size on a 1080p canvas. A single factor scales both axes even on portrait displays.
    let base = (height.min(width) as f32 / 1080.)
        .max(dpi as f32 / 96.)
        .min(4.);
    let mut scale = (base * cfg.scale as f32 / 100.).clamp(0.2, 5.);
    let (spec, gap) = match cfg.style {
        _ if hud => ([(false, 550., 16., 0.65); 3], [0., 0.]),
        Style::Mond => (
            [
                (true, 520., 48., 20.),
                (false, 500., 17., 3.1),
                (false, 500., 18., 2.6),
            ],
            [19., 12.],
        ),
        Style::Minimal => (
            [
                (false, 350., 84., 0.5),
                (false, 450., 15., 2.),
                (false, 0., 0., 0.),
            ],
            [15., 0.],
        ),
        Style::Digital => (
            [
                (false, 800., 108., 1.),
                (false, 550., 18., 2.5),
                (false, 0., 0., 0.),
            ],
            [18., 0.],
        ),
    };
    // Fit at rasterization time, never by scaling the finished texture.
    for _ in 0..4 {
        let lines: Vec<_> = text
            .iter()
            .zip(spec)
            .filter(|(s, _)| !s.is_empty())
            .map(|(s, (display, weight, size, spacing))| {
                shape(s, display, weight, size * scale, spacing * scale)
            })
            .collect();
        let gaps = gap.map(|n| (n * scale).round() as usize);
        let r = (1.65 * scale).round().max(1.) as usize;
        let pad = r * 4 + 1;
        let w = lines.iter().map(|l| l.width).max()? + 2 * pad;
        let h = lines.iter().map(|l| l.height).sum::<usize>() + gaps[0] + gaps[1] + 2 * pad;
        let fit = (width as f32 * 0.96 / w as f32).min(height as f32 * 0.96 / h as f32);
        if fit < 1. {
            scale *= fit * 0.98;
            continue;
        }
        let mut mask = vec![0u8; w * h];
        let mut y = pad;
        for (i, line) in lines.iter().enumerate() {
            for glyph in &line.glyphs {
                let min = glyph.px_bounds().min;
                let x0 = (w - line.width) / 2 + (min.x as i32 - line.left) as usize;
                let y0 = y + (min.y as i32 - line.top) as usize;
                glyph.draw(|x, y, v| {
                    let a = &mut mask[(y0 + y as usize) * w + x0 + x as usize];
                    *a = (*a).max((255. * v).round() as u8);
                });
            }
            y += line.height + gaps.get(i).copied().unwrap_or(0);
        }
        let shadow = cfg.shadow.then(|| shadow_mask(&mask, w, h, r));
        let mut pixels = Vec::with_capacity(4 * w * h);
        for (i, &a) in mask.iter().enumerate() {
            let s = shadow
                .as_ref()
                .and_then(|b| i.checked_sub(w * r).map(|j| b[j]))
                .unwrap_or(0);
            let alpha = u32::from(a);
            let opacity = cfg.opacity.clamp(10, 100) as u32;
            // Premultiplied RGB, foreground over a black shadow, with group opacity.
            pixels.extend(
                cfg.color
                    .map(|c| ((u32::from(c) * alpha * opacity + 12750) / 25500) as u8),
            );
            pixels.push(
                (((alpha + (255 - alpha) * u32::from(s) * 3 / 1020) * opacity + 50) / 100) as u8,
            );
        }
        return Some(Bitmap {
            size: [w as u32, h as u32],
            pixels,
        });
    }
    None
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct Target {
    bounds: Bounds,
    dpi: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Canvas<'a> {
    pub size: [u32; 2],
    pub origin: [i32; 2],
    pub name: &'a str,
    pub monitors: &'a [MonitorDesc],
}

impl Canvas<'_> {
    fn bounds(&self, m: &MonitorDesc) -> Option<Bounds> {
        let [w, h] = self.size;
        if self.name != "SpanAll" {
            return (self.name == m.device_name).then_some(Bounds { x: 0, y: 0, w, h });
        }
        // Use a monitor's virtual desktop origin, including displays left of or above primary.
        let axis = |p: i32, base: i32, len: u32, limit: u32| {
            let start = i64::from(p) - i64::from(base);
            let a = start.max(0);
            let b = (start + i64::from(len)).min(i64::from(limit));
            (b > a).then_some((a as u32, (b - a) as u32))
        };
        let (x, w) = axis(m.x, self.origin[0], m.width, w)?;
        let (y, h) = axis(m.y, self.origin[1], m.height, h)?;
        Some(Bounds { x, y, w, h })
    }

    fn visible(&self, all: bool) -> impl Iterator<Item = (&MonitorDesc, Bounds)> {
        self.monitors
            .iter()
            .filter(move |m| all || m.is_primary)
            .filter_map(|m| {
                let b = self.bounds(m)?;
                (b.w >= 48 && b.h >= 32).then_some((m, b))
            })
    }

    fn targets(&self, all: bool) -> impl Iterator<Item = Target> {
        self.visible(all).map(|(m, bounds)| {
            let mut x = 96;
            let mut y = 96;
            // SAFETY: the borrowed monitor handle is used synchronously and both outputs are valid.
            let dpi = unsafe {
                let handle = MonitorFromPoint(POINT { x: m.x, y: m.y }, MONITOR_DEFAULTTONEAREST);
                if GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok() {
                    x
                } else {
                    96
                }
            };
            Target { bounds, dpi }
        })
    }
}

struct Tile {
    target: Target,
    texture: wgpu::Texture,
    bind: wgpu::BindGroup,
}
impl Tile {
    fn upload(&self, q: &wgpu::Queue, image: &Bitmap) {
        q.write_texture(
            self.texture.as_image_copy(),
            &image.pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(image.size[0] * 4),
                rows_per_image: None,
            },
            self.texture.size(),
        );
    }
}

const SHADER: &str = include_str!("shaders/clock.wgsl");

struct Pipeline {
    render: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}
impl Pipeline {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Desktop clock"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let render = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Desktop clock overlay"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        Self {
            layout: render.get_bind_group_layout(0),
            render,
        }
    }

    fn tile(&self, device: &wgpu::Device, target: Target, [width, height]: [u32; 2]) -> Tile {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Clock RGBA"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Clock image"),
            layout: &self.layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    &texture.create_view(&Default::default()),
                ),
            }],
        });
        Tile {
            target,
            texture,
            bind,
        }
    }
}

#[derive(Default)]
pub(super) struct Layer {
    // Allocated only for a live clock on a targeted surface.
    active: Option<Box<Active>>,
}
struct Active {
    pipeline: Pipeline,
    tiles: Vec<Tile>,
    last_check: u64,
    size: [u32; 2],
    settings: ClockConfig,
    stamp: Stamp,
    #[cfg(test)]
    uploads: u32,
}

impl Layer {
    #[cfg(test)]
    pub(super) fn tile_count(&self) -> Option<usize> {
        self.active.as_ref().map(|a| a.tiles.len())
    }

    pub fn clear(&mut self) -> bool {
        self.active.take().is_some()
    }

    // Returns true when the underlying wallpaper must be presented again, even for a held video frame.
    pub fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        canvas: Canvas<'_>,
        cfg: ClockConfig,
    ) -> bool {
        if !cfg.enabled || canvas.visible(cfg.all_displays).next().is_none() {
            return self.clear();
        }
        let second = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if self.active.as_ref().is_some_and(|a| {
            a.settings == cfg
                && a.size == canvas.size
                && a.last_check == second
                && a.tiles
                    .iter()
                    .map(|t| t.target.bounds)
                    .eq(canvas.visible(cfg.all_displays).map(|(_, b)| b))
        }) {
            return false;
        }
        let stamp = Stamp::now(cfg.seconds);
        let targets = canvas.targets(cfg.all_displays);
        if let Some(active) = self.active.as_mut() {
            active.last_check = second;
            if active.stamp == stamp
                && active.settings == cfg
                && active.size == canvas.size
                && active.tiles.iter().map(|t| t.target).eq(targets)
            {
                return false;
            }
        }
        let active = self.active.get_or_insert_with(|| {
            Box::new(Active {
                pipeline: Pipeline::new(device, format),
                tiles: vec![],
                stamp,
                settings: cfg,
                size: canvas.size,
                last_check: second,
                #[cfg(test)]
                uploads: 0,
            })
        });
        active.refresh(
            device,
            queue,
            stamp,
            cfg,
            canvas.size,
            canvas.targets(cfg.all_displays),
        )
    }

    pub fn draw(&self, encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView, shift: [i32; 2]) {
        let Some(a) = &self.active else { return };
        draw_tiles(encoder, view, &a.pipeline, &a.tiles, |tile, size| {
            tile.target.bounds.shifted(tile.target.bounds.place(size, a.settings), size, shift)
        });
    }
}

fn draw_tiles(
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    pipeline: &Pipeline,
    tiles: &[Tile],
    mut position: impl FnMut(&Tile, [u32; 2]) -> [u32; 2],
) {
    if tiles.is_empty() {
        return;
    }
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("Desktop clock"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            depth_slice: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        occlusion_query_set: None,
        timestamp_writes: None,
        multiview_mask: None,
    });
    pass.set_pipeline(&pipeline.render);
    for tile in tiles {
        let (w, h) = (tile.texture.width(), tile.texture.height());
        let [x, y] = position(tile, [w, h]);
        pass.set_viewport(x as f32, y as f32, w as f32, h as f32, 0., 1.);
        pass.set_bind_group(0, &tile.bind, &[]);
        pass.draw(0..3, 0..1);
    }
}

use super::stats::{Placement, Reading, Stats};
type HudKey = (ClockConfig, Stats, Reading);

#[derive(Default)]
pub(super) struct Hud(Option<Box<HudCache>>);
struct HudCache {
    key: HudKey,
    text: String,
    pipeline: Pipeline,
    tiles: Vec<Tile>,
    positions: Vec<[u32; 2]>,
    size: [u32; 2],
    checked: std::time::Instant,
    clock_size: Vec<[u32; 2]>,
}

fn hud_position(target: Target, key: HudKey, size: [u32; 2], clock_size: [u32; 2]) -> [u32; 2] {
    let b = target.bounds;
    let dx = b.w.saturating_sub(size[0]);
    let dy = b.h.saturating_sub(size[1]);
    let inset = (target.dpi / 4).min(dx);
    let bottom = dy.saturating_sub(target.dpi * 2 / 3);
    let (x, y) = match key.1.placement {
        Placement::BottomLeft => (inset, bottom),
        Placement::BottomRight => (dx - inset, bottom),
        Placement::TopRight => (dx - inset, inset.min(dy)),
        Placement::UnderClock if clock_size[1] == 0 => (dx / 2, dy / 5),
        Placement::UnderClock => {
            let [cx, cy] = b.place(clock_size, key.0);
            let x = (cx - b.x + clock_size[0] / 2).saturating_sub(size[0] / 2);
            let below = cy - b.y + clock_size[1];
            let y = if below <= dy {
                below
            } else {
                (cy - b.y).saturating_sub(size[1])
            };
            (x.min(dx), y.min(dy))
        }
    };
    let shift = |p: u32, offset: i16, axis: u32, limit: u32| {
        (p as f32 + offset as f32 * axis as f32 / 1000.).round().clamp(0., limit as f32) as u32
    };
    [b.x + shift(x, key.1.offset_x, b.w, dx), b.y + shift(y, key.1.offset_y, b.h, dy)]
}

pub(crate) fn hud_preview_position(cfg: ClockConfig, stats: Stats, [w, h]: [u32; 2], size: [u32; 2]) -> [u32; 2] {
    let target = Target { bounds: Bounds { x: 0, y: 0, w, h }, dpi: (h / 7).clamp(8, 96) };
    hud_position(target, (cfg, stats, Reading::default()), size, [0; 2])
}

impl Hud {
    pub(super) fn text(&self) -> Option<&str> {
        self.0
            .as_ref()
            .filter(|c| !c.tiles.is_empty())
            .map(|c| c.text.as_str())
    }
    pub fn clear(&mut self) -> bool {
        self.0.take().is_some()
    }
    pub fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        canvas: Canvas<'_>,
        key: HudKey,
        clock: &Layer,
    ) -> bool {
        let (cfg, stats, reading) = key;
        if !stats.visible()
            || reading == Reading::default()
            || canvas.visible(cfg.all_displays).next().is_none()
        {
            return self.clear();
        }
        let sizes = || {
            clock.active.iter().flat_map(|a| {
                a.tiles
                    .iter()
                    .map(|t| [t.texture.width(), t.texture.height()])
            })
        };
        let now = std::time::Instant::now();
        if let Some(c) = &mut self.0
            && c.key == key
            && c.size == canvas.size
            && c.clock_size.iter().copied().eq(sizes())
        {
            if c.checked.elapsed().as_secs() < 2 {
                return false;
            }
            c.checked = now;
            if c.tiles
                .iter()
                .map(|t| t.target)
                .eq(canvas.targets(cfg.all_displays))
            {
                return false;
            }
        }
        let text = stats.text(reading);
        if text.is_empty() {
            return self.clear();
        }
        let c = self.0.get_or_insert_with(|| {
            Box::new(HudCache {
                key,
                text: String::new(),
                pipeline: Pipeline::new(device, format),
                tiles: vec![],
                positions: vec![],
                size: canvas.size,
                checked: now,
                clock_size: vec![],
            })
        });
        c.key = key;
        c.text = text.clone();
        c.checked = now;
        c.size = canvas.size;
        c.positions.clear();
        c.clock_size.clear();
        c.clock_size.extend(sizes());
        for (i, target) in canvas.targets(cfg.all_displays).enumerate() {
            let b = target.bounds;
            let Some(image) = stats_bitmap(cfg, stats, text.clone(), [b.w, b.h], target.dpi) else {
                continue;
            };
            let n = c.positions.len();
            let pos = hud_position(
                target,
                key,
                image.size,
                c.clock_size.get(i).copied().unwrap_or_default(),
            );
            c.positions.push(pos);
            if let Some(tile) = c.tiles.get_mut(n) {
                if [tile.texture.width(), tile.texture.height()] != image.size {
                    *tile = c.pipeline.tile(device, target, image.size);
                }
                tile.target = target;
            } else {
                c.tiles.push(c.pipeline.tile(device, target, image.size));
            }
            c.tiles[n].upload(queue, &image);
        }
        c.tiles.truncate(c.positions.len());
        true
    }
    pub fn draw(&self, encoder: &mut wgpu::CommandEncoder, view: &wgpu::TextureView, shift: [i32; 2]) {
        if let Some(c) = &self.0 {
            let mut positions = c.positions.iter().copied();
            draw_tiles(encoder, view, &c.pipeline, &c.tiles, |tile, size| {
                tile.target.bounds.shifted(positions.next().unwrap_or_default(), size, shift)
            });
        }
    }
}

impl Active {
    fn refresh(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        stamp: Stamp,
        cfg: ClockConfig,
        size: [u32; 2],
        targets: impl Iterator<Item = Target>,
    ) -> bool {
        // Position-only edits reuse the GPU texture. The pass changes just the viewport.
        let old = self.settings;
        let repaint = self.stamp != stamp
            || old.style != cfg.style
            || old.seconds != cfg.seconds
            || old.twelve_hour != cfg.twelve_hour
            || old.scale != cfg.scale
            || old.opacity != cfg.opacity
            || old.color != cfg.color
            || old.shadow != cfg.shadow;
        self.stamp = stamp;
        self.settings = cfg;
        self.size = size;
        let mut n = 0;
        for target in targets {
            if !repaint && self.tiles.get(n).is_some_and(|t| t.target == target) {
                n += 1;
                continue;
            }
            let b = target.bounds;
            let Some(image) = rasterize(cfg, stamp, [b.w, b.h], target.dpi) else {
                continue;
            };
            if let Some(tile) = self.tiles.get_mut(n) {
                if [tile.texture.width(), tile.texture.height()] != image.size {
                    *tile = self.pipeline.tile(device, target, image.size);
                }
                tile.target = target;
            } else {
                self.tiles
                    .push(self.pipeline.tile(device, target, image.size));
            }
            self.tiles[n].upload(queue, &image);
            #[cfg(test)]
            {
                self.uploads += 1;
            }
            n += 1;
        }
        self.tiles.truncate(n);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_offsets_cannot_escape_a_span_viewport() {
        let target = Target { bounds: Bounds { x: 480, y: 150, w: 1440, h: 750 }, dpi: 144 };
        for (offset, expected) in [(-1000, [480, 150]), (1000, [1620, 840])] {
            let stats = Stats { offset_x: offset, offset_y: offset, ..Default::default() };
            let key = (ClockConfig::default(), stats, Reading::default());
            assert_eq!(hud_position(target, key, [300, 60], [600, 150]), expected);
        }
    }
    use crate::config::AppConfig;
    use crate::engine::thumbnail::with_test_device;

    fn sample(hour: u16, second: u16, seconds: bool) -> Stamp {
        Stamp::new(
            SYSTEMTIME {
                wYear: 2026,
                wMonth: 12,
                wDayOfWeek: 3,
                wDay: 16,
                wHour: hour,
                wMinute: 59,
                wSecond: second,
                ..Default::default()
            },
            seconds,
        )
    }

    #[test]
    fn legacy_and_partial_clock_configuration() {
        let cfg: AppConfig = toml::from_str("fps_cap = 60\nactive_wallpaper = 'old'").unwrap();
        assert_eq!(cfg.clock, ClockConfig::default());
        assert!(!cfg.clock.enabled);
        let mut cfg: AppConfig =
            toml::from_str("[clock]\nenabled = true\nscale = 255\nopacity = 0\noffset_x = -900")
                .unwrap();
        cfg.sanitize_and_migrate();
        assert_eq!(
            cfg.clock,
            ClockConfig {
                enabled: true,
                scale: 200,
                opacity: 10,
                offset_x: -500,
                ..Default::default()
            }
        );
        assert!(cfg.clock.shadow);
        assert_eq!(cfg.clock.style, Style::Mond);
        assert_eq!(
            toml::from_str::<AppConfig>(&toml::to_string(&cfg).unwrap())
                .unwrap()
                .clock,
            cfg.clock
        );
    }

    #[test]
    fn three_styles_include_spaced_mond_weekdays_and_correct_day_periods() {
        let mut c = ClockConfig::default();
        assert_eq!(
            sample(13, 42, false).lines(c),
            ["WEDNESDAY", "16 DECEMBER, 2026.", "- 13:59 -"]
        );
        let spaced = shape("WEDNESDAY", true, 520., 48., 20.);
        let compact = shape("WEDNESDAY", true, 520., 48., 0.);
        assert_eq!(spaced.width - compact.width, 160);
        for style in [Style::Mond, Style::Minimal, Style::Digital] {
            c.style = style;
            for seconds in [false, true] {
                c.seconds = seconds;
                for (h, twelve, expected) in [
                    (0, true, "12:59 AM"),
                    (12, true, "12:59 PM"),
                    (13, true, "01:59 PM"),
                    (23, false, "23:59"),
                ] {
                    c.twelve_hour = twelve;
                    let lines = sample(h, 42, seconds).lines(c);
                    let time = if seconds {
                        expected.replace(":59", ":59:42")
                    } else {
                        expected.into()
                    };
                    match style {
                        Style::Mond => assert_eq!(lines[2], format!("- {time} -")),
                        Style::Minimal => assert_eq!(
                            lines,
                            [time, "WEDNESDAY  /  16 DECEMBER".into(), String::new()]
                        ),
                        Style::Digital => {
                            assert_eq!(lines, [time, "16 DECEMBER, 2026".into(), String::new()])
                        }
                    }
                }
            }
        }
    }

    fn display(name: &str, x: i32, width: u32, height: u32) -> MonitorDesc {
        MonitorDesc {
            interface_id: String::new(),
            device_name: name.into(),
            index: 0,
            is_primary: x == 0,
            x,
            y: 0,
            width,
            height,
        }
    }

    #[test]
    fn mixed_span_bounds_dpi_and_extreme_offsets_are_safe() {
        let monitors = [
            display("left", -1080, 1080, 1920),
            display("main", 0, 3840, 1080),
        ];
        let canvas = Canvas {
            size: [4920, 1920],
            origin: [-1080, 0],
            name: "SpanAll",
            monitors: &monitors,
        };
        assert_eq!(
            canvas.bounds(&monitors[1]).unwrap(),
            Bounds {
                x: 1080,
                y: 0,
                w: 3840,
                h: 1080
            }
        );
        assert_eq!(canvas.targets(false).count(), 1);
        assert_eq!(canvas.targets(true).count(), 2);
        for m in &monitors {
            let b = canvas.bounds(m).unwrap();
            for sign in [-1, 1] {
                let cfg = ClockConfig {
                    offset_x: 500 * sign,
                    offset_y: 1000 * sign,
                    scale: 200,
                    seconds: true,
                    twelve_hour: true,
                    ..Default::default()
                };
                let image = rasterize(cfg, sample(13, 59, true), [b.w, b.h], 192).unwrap();
                let [x, y] = b.place(image.size, cfg);
                assert!(
                    x >= b.x
                        && x + image.size[0] <= b.x + b.w
                        && y >= b.y
                        && y + image.size[1] <= b.y + b.h
                );
            }
        }
        assert!(rasterize(ClockConfig::default(), sample(0, 0, false), [0, 0], 96).is_none());
    }

    #[test]
    fn clock_uploads_only_on_changed_content_and_drops_on_pause() {
        crate::engine::shaders::validate_wgsl(SHADER).unwrap();
        assert_eq!(sample(5, 0, false), sample(5, 59, false));
        assert_ne!(sample(5, 0, true), sample(5, 1, true));
        with_test_device(|device, queue| {
            let monitors = [display("main", 0, 1920, 1080)];
            let canvas = || Canvas {
                size: [1920, 1080],
                origin: [0, 0],
                name: "main",
                monitors: &monitors,
            };
            let mut layer = Layer::default();
            let mut cfg = ClockConfig::default();
            let format = wgpu::TextureFormat::Rgba8Unorm;
            assert!(!layer.update(device, queue, format, canvas(), cfg));
            assert!(layer.active.is_none());
            cfg.enabled = true;
            assert!(layer.update(device, queue, format, canvas(), cfg));
            let a = layer.active.as_mut().unwrap();
            let mut target = a.tiles[0].target;
            let mut apply = |stamp, cfg, target| {
                a.refresh(
                    device,
                    queue,
                    stamp,
                    cfg,
                    [1920, 1080],
                    std::iter::once(target),
                );
                a.uploads
            };
            let count = apply(sample(13, 0, false), cfg, target);
            cfg.offset_x = 10;
            assert_eq!(apply(sample(13, 59, false), cfg, target), count);
            cfg.seconds = true;
            assert_eq!(apply(sample(13, 0, true), cfg, target), count + 1);
            assert_eq!(apply(sample(13, 1, true), cfg, target), count + 2);
            cfg.style = Style::Digital;
            assert_eq!(apply(sample(13, 1, true), cfg, target), count + 3);
            target.dpi += 24;
            assert_eq!(apply(sample(13, 1, true), cfg, target), count + 4);
            target.bounds.w = 960;
            assert_eq!(apply(sample(13, 1, true), cfg, target), count + 5);
            assert!(layer.clear());
            assert!(layer.active.is_none());
            assert!(layer.update(device, queue, format, canvas(), cfg));
            cfg.enabled = false;
            assert!(layer.update(device, queue, format, canvas(), cfg));
        });
    }

    #[test]
    fn clock_live_retarget_unplug_pause_and_resume_with_seconds() {
        let screens = [
            display("left", -400, 400, 720),
            display("main", 0, 1200, 480),
        ];
        with_test_device(|device, queue| {
            let mut layer = Layer::default();
            let mut c = ClockConfig {
                enabled: true,
                seconds: true,
                scale: 50,
                ..Default::default()
            };
            let update = |l: &mut Layer, name: &str, monitors: &[MonitorDesc], cfg| {
                l.update(
                    device,
                    queue,
                    wgpu::TextureFormat::Rgba8Unorm,
                    Canvas {
                        size: [1600, 720],
                        origin: [-400, 0],
                        name,
                        monitors,
                    },
                    cfg,
                )
            };
            assert!(!update(&mut layer, "left", &screens, c));
            for i in 0..6 {
                c.style = [Style::Digital, Style::Minimal, Style::Mond][i % 3];
                c.all_displays = true;
                assert!(update(&mut layer, "SpanAll", &screens, c));
                assert_eq!(layer.active.as_ref().unwrap().tiles.len(), 2);
                assert!(update(&mut layer, "SpanAll", &screens[1..], c));
                assert_eq!(layer.active.as_ref().unwrap().tiles.len(), 1);
                c.all_displays = false;
                assert!(update(&mut layer, "SpanAll", &screens, c));
                let a = layer.active.as_ref().unwrap();
                assert_eq!(a.tiles.len(), 1);
                assert_eq!(a.tiles[0].target.bounds.x, 400);
                assert!(layer.clear());
                assert!(!layer.clear());
                assert!(layer.active.is_none());
                queue.submit([]);
            }
            c.all_displays = true;
            assert!(update(&mut layer, "left", &screens, c));
            assert!(update(&mut layer, "left", &[], c));
            assert!(layer.active.is_none());
        });
    }

    #[test]
    fn stats_overlay_is_cached_clamped_and_released() {
        let monitors = [display("main", 0, 1920, 1080)];
        let canvas = Canvas {
            size: [1920, 1080],
            origin: [0, 0],
            name: "main",
            monitors: &monitors,
        };
        let cfg = ClockConfig {
            enabled: true,
            ..Default::default()
        };
        let sample = Reading {
            cpu: Some(12),
            gpu: Some(4),
            ram: Some((114, 32)),
            battery: Some(83),
            fps: Some(60),
        };
        with_test_device(|device, queue| {
            let format = wgpu::TextureFormat::Rgba8Unorm;
            let mut layer = Layer::default();
            let mut hud = Hud::default();
            layer.update(device, queue, format, canvas, cfg);
            for placement in [
                Placement::UnderClock,
                Placement::BottomLeft,
                Placement::BottomRight,
                Placement::TopRight,
            ] {
                let stats = Stats {
                    enabled: true,
                    battery: true,
                    fps: true,
                    placement,
                    ..Default::default()
                };
                let key = (cfg, stats, sample);
                assert!(hud.update(device, queue, format, canvas, key, &layer));
                assert!(!hud.update(device, queue, format, canvas, key, &layer));
                let c = hud.0.as_ref().unwrap();
                assert_eq!(c.tiles.len(), 1);
                let [x, y] = c.positions[0];
                assert!(
                    x + c.tiles[0].texture.width() <= 1920
                        && y + c.tiles[0].texture.height() <= 1080
                );
                if let Some(dir) = std::env::var_os("OURWALLPAPER_CLOCK_SHOTS") {
                    let pixels = crate::engine::thumbnail::render_builtin_shader_frame_sized(
                        device,
                        queue,
                        &crate::engine::shaders::BUILTIN_SHADERS[0],
                        1920,
                        1080,
                        1.,
                        [1., 1., 0., 1.],
                        Some((&layer, Some(&hud))),
                    )
                    .unwrap();
                    image::save_buffer(
                        std::path::PathBuf::from(dir).join(format!("Hud{placement:?}.png")),
                        &pixels,
                        1920,
                        1080,
                        image::ColorType::Rgba8,
                    )
                    .unwrap();
                }
            }
            assert!(hud.clear());
            assert!(hud.0.is_none());
        });
    }

    #[test]
    fn clock_gpu_composite_matches_wallpaper_outside_the_tile() {
        use crate::engine::thumbnail::render_builtin_shader_frame_sized;
        let monitors = [display("main", 0, 1920, 1080)];
        with_test_device(|device, queue| {
            let render = |layer: Option<&Layer>| {
                render_builtin_shader_frame_sized(
                    device,
                    queue,
                    &crate::engine::shaders::BUILTIN_SHADERS[0],
                    1920,
                    1080,
                    1.,
                    [1., 1., 0., 1.],
                    layer.map(|l| (l, None)),
                )
                .unwrap()
            };
            let clean = render(None);
            let mut layer = Layer::default();
            for style in [Style::Mond, Style::Minimal, Style::Digital] {
                let cfg = ClockConfig {
                    enabled: true,
                    style,
                    position: Position::Center,
                    ..Default::default()
                };
                let canvas = Canvas {
                    size: [1920, 1080],
                    origin: [0, 0],
                    name: "main",
                    monitors: &monitors,
                };
                layer.update(device, queue, wgpu::TextureFormat::Rgba8Unorm, canvas, cfg);
                let pixels = render(Some(&layer));
                assert_eq!(&pixels[..1920 * 4 * 300], &clean[..1920 * 4 * 300]);
                assert!(pixels.iter().zip(&clean).filter(|(a, b)| a != b).count() > 3000);
                if let Some(dir) = std::env::var_os("OURWALLPAPER_CLOCK_SHOTS") {
                    let path = std::path::PathBuf::from(dir).join(format!("{style:?}.png"));
                    image::save_buffer(path, &pixels, 1920, 1080, image::ColorType::Rgba8).unwrap();
                }
            }
        });
    }

    #[test]
    fn seconds_stay_aligned_and_shadow_is_visible_on_bright_background() {
        for style in [Style::Mond, Style::Minimal, Style::Digital] {
            let cfg = ClockConfig {
                enabled: true,
                style,
                seconds: true,
                shadow: false,
                ..Default::default()
            };
            let render = |sec, c| rasterize(c, sample(10, sec, true), [1920, 1080], 96).unwrap();
            let flat = render(11, cfg);
            let other = render(58, cfg);
            assert_eq!(flat.size, other.size);
            let shaded = render(
                11,
                ClockConfig {
                    shadow: true,
                    ..cfg
                },
            );
            assert_eq!(flat.size, shaded.size);
            assert!(
                flat.pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| (1..255).contains(&p[3]))
            );
            assert!(
                shaded
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[0] == 0 && p[3] > 20)
            );
            let translucent = render(11, ClockConfig { opacity: 10, ..cfg });
            assert!(
                translucent
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[..3].iter().all(|&v| v <= p[3]))
            );
            assert!(
                translucent
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[3] <= 26)
            );
        }
    }

    #[test]
    fn gpu_span_targets_each_monitor_without_stretching_or_leaking_into_gaps() {
        use crate::engine::thumbnail::readback_texture_rgba;
        let monitors = [
            display("portrait", -480, 480, 900),
            display("main", 0, 1440, 700),
        ];
        with_test_device(|device, queue| {
            let format = wgpu::TextureFormat::Bgra8Unorm;
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Bright wallpaper"),
                size: wgpu::Extent3d {
                    width: 1920,
                    height: 900,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&Default::default());
            let mut layer = Layer::default();
            for all_displays in [true, false] {
                let cfg = ClockConfig {
                    enabled: true,
                    all_displays,
                    position: Position::Center,
                    ..Default::default()
                };
                let canvas = Canvas {
                    size: [1920, 900],
                    origin: [-480, 0],
                    name: "SpanAll",
                    monitors: &monitors,
                };
                assert!(layer.update(device, queue, format, canvas, cfg));
                let mut encoder = device.create_command_encoder(&Default::default());
                {
                    let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("Daylight"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: 0.78,
                                    g: 0.78,
                                    b: 0.78,
                                    a: 1.,
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        ..Default::default()
                    });
                }
                layer.draw(&mut encoder, &view, [0; 2]);
                let buf = device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: 1920 * 900 * 4,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                let pixels =
                    readback_texture_rgba(device, queue, encoder, &tex, &buf, 1920 * 4, 1920 * 4)
                        .unwrap();
                let mut left = false;
                let mut right = false;
                for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
                    if p[0] != pixels[0] {
                        let (x, y) = (i % 1920, i / 1920);
                        if x < 480 {
                            left = true;
                            assert!((300..600).contains(&y));
                        } else {
                            right = true;
                            assert!((180..520).contains(&y));
                        }
                    }
                }
                assert_eq!(left, all_displays);
                assert!(right);
                assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[0] < 180));
                if all_displays && let Some(dir) = std::env::var_os("OURWALLPAPER_CLOCK_SHOTS") {
                    image::save_buffer(
                        std::path::PathBuf::from(dir).join("Span-shadow.png"),
                        &pixels,
                        1920,
                        900,
                        image::ColorType::Rgba8,
                    )
                    .unwrap();
                }
            }
        });
    }
}

#[test]
fn oled_motion_is_slow_bounded_and_clamped_per_display() {
    let b = Bounds { x: 2560, y: 240, w: 1920, h: 1080 };
    assert_eq!(pixel_shift(0), pixel_shift(179));
    assert_eq!(b.shifted([2560, 240], [100, 24], [-1, -1]), [2560, 240]);
    assert_eq!(b.shifted([4380, 1296], [100, 24], [1, 1]), [4380, 1296]);
    for i in 0..8 {
        let [x, y] = pixel_shift(i * 180);
        let [u, v] = pixel_shift((i + 1) * 180);
        assert!(x.abs() <= 1 && y.abs() <= 1);
        assert_eq!((x - u).abs() + (y - v).abs(), 1);
    }
}
