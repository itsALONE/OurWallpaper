use super::*;

const COBALT: Color32 = Color32::from_rgb(78, 108, 231);

// Quantize a small sample instead of averaging opposing hues into gray.
pub(super) fn dominant(rgba: &[u8]) -> Color32 {
    let mut bins = [[0_u32; 4]; 512];
    let mut count = 0;
    for p in rgba
        .as_chunks::<4>().0.iter()
        .step_by((rgba.len() / 4).div_ceil(2048).max(1))
    {
        count += 1;
        let [r, g, b] = [p[0], p[1], p[2]];
        let peak = r.max(g).max(b);
        let range = peak - r.min(g).min(b);
        if p[3] < 160 || peak < 65 || range < 16 {
            continue;
        }
        let bin =
            &mut bins[((r as usize >> 5) << 6) | ((g as usize >> 5) << 3) | (b as usize >> 5)];
        bin[0] += 1;
        for (sum, channel) in bin[1..].iter_mut().zip([r, g, b]) {
            *sum += u32::from(channel);
        }
    }
    let Some(&[n, r, g, b]) = bins.iter().max_by_key(|bin| bin[0]) else {
        return COBALT;
    };
    if n == 0 || n * 160 < count {
        return COBALT;
    }
    let [r, g, b] = [r, g, b].map(|v| v as f32 / n as f32);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let saturation = ((max - min) / max).clamp(0.26, 0.68);
    let level = max.clamp(156., 224.);
    let map = |v: f32| (level * (1. - saturation * (max - v) / (max - min).max(1.))).round() as u8;
    Color32::from_rgb(map(r), map(g), map(b))
}

pub(super) struct Ambient {
    colors: HashMap<egui::TextureId, Color32>,
    mask: Option<TextureHandle>,
    from: Color32,
    target: Color32,
    color: Color32,
    start: f64,
}

impl Default for Ambient {
    fn default() -> Self {
        Self {
            colors: HashMap::new(),
            mask: None,
            from: COBALT,
            target: COBALT,
            color: COBALT,
            start: 0.,
        }
    }
}

impl Ambient {
    pub(super) fn record(
        &mut self,
        tex: &TextureHandle,
        data: &[u8],
        library: &HashMap<String, TextureHandle>,
        discover: &HashMap<String, TextureHandle>,
    ) {
        if self.colors.len() > library.len() + discover.len() + 32 {
            let live: HashSet<_> = library
                .values()
                .chain(discover.values())
                .map(TextureHandle::id)
                .collect();
            self.colors.retain(|id, _| live.contains(id));
        }
        self.colors.insert(tex.id(), dominant(data));
    }

    pub(super) fn update(&mut self, ctx: &egui::Context, thumb: Option<&TextureHandle>) {
        self.mask.get_or_insert_with(|| {
            let mut pixels = Vec::with_capacity(192 * 192);
            for y in 0..192 {
                for x in 0..192 {
                    let dx = (x as f32 - 95.5) / 95.5;
                    let dy = (y as f32 - 95.5) / 95.5;
                    let fade = (1. - dx * dx - dy * dy).max(0.);
                    pixels.push(Color32::from_white_alpha((fade * fade * 255.).round() as u8));
                }
            }
            ctx.load_texture(
                "Studio ambient falloff",
                ColorImage::new([192, 192], pixels),
                TextureOptions::LINEAR,
            )
        });
        let next = thumb
            .and_then(|t| self.colors.get(&t.id()))
            .copied()
            .unwrap_or(COBALT);
        if self.target == next && self.color == next {
            return;
        }
        let now = ctx.input(|i| i.time);
        if next != self.target {
            self.from = self.color;
            self.target = next;
            self.start = now;
        }
        let t = ((now - self.start) / 0.38).clamp(0., 1.) as f32;
        self.color = lerp_color(self.from, self.target, t * t * (3. - 2. * t));
        if t < 1. {
            ctx.request_repaint();
        }
    }

    pub(super) fn paint(&self, ui: &egui::Ui, inspector: bool) {
        let Some(mask) = &self.mask else {
            return;
        };
        let r = ui.max_rect().expand(16.);
        let (center, size, alpha) = if inspector {
            (
                pos2(r.center().x, r.top() + 127.),
                Vec2::new(r.width() * 1.7, 490.),
                82,
            )
        } else {
            (
                pos2(r.left() + r.width().min(900.) * 0.32, r.top() - 22.),
                Vec2::new((r.width() * 2.1).min(1640.), 540.),
                50,
            )
        };
        let c = self.color;
        ui.painter().image(
            mask.id(),
            Rect::from_center_size(center, size),
            Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dark_transparent_or_neutral_art_uses_cobalt() {
        for pixel in [[14, 18, 30, 255], [255, 255, 255, 255], [245, 130, 30, 0]] {
            assert_eq!(dominant(&pixel), COBALT);
        }
        assert_eq!(dominant(&[]), COBALT);
    }
    #[test]
    fn dominant_hue_wins_and_chroma_is_bounded() {
        let mut rgba = [255, 0, 0, 255].repeat(96);
        rgba.extend_from_slice(&[0, 255, 20, 255].repeat(60));
        let c = dominant(&rgba);
        assert_eq!(c.r(), 224);
        assert_eq!(c.g(), c.b());
        assert!((71..=73).contains(&c.b()));
        let c = dominant(&[22, 89, 56, 255]);
        assert_eq!(c.g(), 156);
        assert!(c.g() > c.b() && c.b() > c.r());
    }
    #[test]
    fn color_transition_finishes_and_tracks_the_live_texture() {
        let ctx = egui::Context::default();
        let mut state = Ambient::default();
        let pixels = [255, 0, 0, 255];
        let tex = ctx.load_texture(
            "test",
            ColorImage::from_rgba_unmultiplied([1, 1], &pixels),
            TextureOptions::LINEAR,
        );
        state.record(&tex, &pixels, &HashMap::new(), &HashMap::new());
        for (time, expected) in [(0., COBALT), (0.5, dominant(&pixels))] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ui| state.update(ui.ctx(), Some(&tex)),
            );
            out.textures_delta.clear();
            assert_eq!(state.color, expected);
        }
    }
}
