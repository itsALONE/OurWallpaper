//! Moving pictures for the Active wallpaper card and the display map.
//! The engine sends small copies of the frames it plays. A paused display keeps its last picture.

use super::*;
use crate::config::normalize_path_key;
use crate::engine::hover_preview::{HOVER_PREVIEW_H, HOVER_PREVIEW_W};
use crate::platform::win32_desktop::studio_in_view;
use eframe::egui::{ColorImage, TextureOptions};
use std::cell::Cell;

const VIEW_CHECK: Duration = Duration::from_millis(300);
const RETRY_AFTER: Duration = Duration::from_secs(3);

/// What one physical display shows right now.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Display {
    pub(super) name: String,
    pub(super) wallpaper: String,
    /// Path key of a local video. Everything else keeps its thumbnail.
    pub(super) video: Option<String>,
    pub(super) paused: bool,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    wanted: AtomicBool,
    frames: Mutex<HashMap<String, ColorImage>>,
}

struct Picture {
    image: Arc<ColorImage>,
    texture: TextureHandle,
}

#[derive(Default)]
pub(super) struct LivePreviews {
    shared: Arc<Shared>,
    started: bool,
    /// Newest picture per video path key.
    playing: HashMap<String, Picture>,
    /// Display name to the video and picture it stopped on.
    frozen: HashMap<String, (String, TextureHandle)>,
    any_playing: bool,
    seen: Cell<bool>,
}

impl LivePreviews {
    /// Call before drawing the inspector. `end_frame` stops the stream when nothing was visible.
    pub(super) fn sync(&mut self, ctx: &egui::Context, displays: &[Display]) {
        self.any_playing = displays.iter().any(|d| d.video.is_some() && !d.paused);

        // Freeze before taking newer frames, so the picture is the one last seen.
        self.frozen.retain(|name, (video, _)| {
            displays.iter().any(|d| d.paused && d.name == *name && d.video.as_ref() == Some(video))
        });
        for display in displays.iter().filter(|d| d.paused) {
            if !self.frozen.contains_key(&display.name)
                && let Some(video) = &display.video
                && let Some(picture) = self.playing.get(video)
            {
                let image = Arc::clone(&picture.image);
                let texture = ctx.load_texture("studio_frozen_preview", image, TextureOptions::LINEAR);
                self.frozen.insert(display.name.clone(), (video.clone(), texture));
            }
        }

        self.playing.retain(|video, _| displays.iter().any(|d| d.video.as_ref() == Some(video)));
        let frames = std::mem::take(&mut *self.shared.frames.lock().unwrap_or_else(|e| e.into_inner()));
        for (video, frame) in frames {
            if !displays.iter().any(|d| d.video.as_ref() == Some(&video)) { continue; }
            let image = Arc::new(frame);
            match self.playing.get_mut(&video) {
                Some(picture) => {
                    picture.texture.set(Arc::clone(&image), TextureOptions::LINEAR);
                    picture.image = image;
                }
                None => {
                    let texture = ctx.load_texture(
                        "studio_live_preview", Arc::clone(&image), TextureOptions::LINEAR);
                    self.playing.insert(video, Picture { image, texture });
                }
            }
        }
    }

    pub(super) fn end_frame(&mut self, ctx: &egui::Context) {
        let wanted = self.seen.take() && self.any_playing;
        self.shared.wanted.store(wanted, Ordering::Release);
        if wanted && !self.started {
            let (shared, ctx) = (Arc::clone(&self.shared), ctx.clone());
            self.started = std::thread::Builder::new()
                .name("ourwallpaper-live-preview".to_string())
                .spawn(move || run_worker(&shared, &ctx))
                .is_ok();
        }
    }

    /// The picture for `display`, drawn at a place that is currently `visible` or scrolled away.
    pub(super) fn picture(&self, display: &Display, visible: bool) -> Option<&TextureHandle> {
        let video = display.video.as_ref()?;
        if visible { self.seen.set(true); }
        match self.frozen.get(&display.name) {
            Some((frozen, texture)) if frozen == video => Some(texture),
            _ => self.playing.get(video).map(|p| &p.texture),
        }
    }
}

impl Drop for LivePreviews {
    fn drop(&mut self) {
        // The worker ends by itself. Do not hold up closing Studio.
        self.shared.stop.store(true, Ordering::Release);
    }
}

/// With all displays selected, prefer one that is still moving.
pub(super) fn active_card_display<'a>(
    displays: &'a [Display],
    selected: Option<&str>,
    wallpaper: &str,
) -> Option<&'a Display> {
    let mut showing = displays.iter()
        .filter(|d| d.wallpaper == wallpaper && selected.is_none_or(|name| d.name == name));
    let first = showing.next()?;
    if !first.paused { return Some(first); }
    Some(showing.find(|d| !d.paused).unwrap_or(first))
}

/// Mirrors the engine: a span keeps running until every display is covered.
pub(super) fn paused_displays(
    monitors: &[MonitorDesc],
    layout: MonitorLayout,
    engine: Option<(EngineRunState, &[String])>,
) -> Vec<bool> {
    let Some((state, covered)) = engine else { return vec![true; monitors.len()] };
    let hidden = |m: &MonitorDesc| covered.contains(&m.device_name);
    let all_hidden = monitors.iter().all(hidden);
    monitors.iter()
        .map(|m| state == EngineRunState::Paused
            || if layout == MonitorLayout::SpanAll { all_hidden } else { hidden(m) })
        .collect()
}

impl ControlPanelApp {
    pub(super) fn live_displays(&self) -> Vec<Display> {
        let live = self.telemetry.as_ref().map(|t| (&t.config, t.displayed_wallpapers.as_slice()));
        let engine = self.telemetry.as_ref().map(|t| (t.state, t.paused_monitors.as_slice()));
        let paused = paused_displays(&self.known_monitors, self.local_config.monitor_layout, engine);
        self.known_monitors.iter().zip(paused).map(|(m, paused)| {
            let id = inspector_wallpaper(&self.local_config, Some(&m.device_name), live);
            let video = self.local_config.custom_wallpapers.iter()
                .find(|w| w.id == id && w.kind.is_video())
                .map(|w| normalize_path_key(&w.path));
            Display { name: m.device_name.clone(), wallpaper: id.to_owned(), video, paused }
        }).collect()
    }
}

fn run_worker(shared: &Shared, ctx: &egui::Context) {
    let mut checked: Option<Instant> = None;
    let mut in_view = false;
    // The engine copies frames only while this connection is open.
    let mut wanted = || {
        if checked.is_none_or(|t| t.elapsed() >= VIEW_CHECK) {
            checked = Some(Instant::now());
            in_view = studio_in_view(CONTROL_PANEL_TITLE);
        }
        in_view && shared.wanted.load(Ordering::Acquire) && !shared.stop.load(Ordering::Acquire)
    };
    while !shared.stop.load(Ordering::Acquire) {
        if !wanted() {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let result = crate::ipc::watch_previews(&mut wanted, |video, rgba| {
            let size = [HOVER_PREVIEW_W as usize, HOVER_PREVIEW_H as usize];
            let image = ColorImage::from_rgba_unmultiplied(size, &rgba);
            shared.frames.lock().unwrap_or_else(|e| e.into_inner()).insert(video, image);
            ctx.request_repaint();
        });
        if result.is_err() {
            // The engine is closed, restarting or older. Thumbnails stay in place.
            std::thread::sleep(RETRY_AFTER);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(index: usize) -> MonitorDesc {
        MonitorDesc { interface_id: String::new(), device_name: format!("D{index}"), index,
            is_primary: index == 1, x: 0, y: 0, width: 1920, height: 1080 }
    }

    fn display(name: &str, wallpaper: &str, paused: bool) -> Display {
        Display { name: name.into(), wallpaper: wallpaper.into(), paused,
            video: Some(format!("{wallpaper}.mp4")) }
    }

    #[test]
    fn previews_pause_with_the_engine() {
        let monitors = [monitor(1), monitor(2)];
        let covered = ["D1".to_string()];
        let both = ["D1".to_string(), "D2".to_string()];
        let check = |layout, state, covered: &[String]| {
            paused_displays(&monitors, layout, Some((state, covered)))
        };
        use EngineRunState::{Paused, Rendering};
        use MonitorLayout::{PerMonitor, SpanAll};
        assert_eq!(check(PerMonitor, Rendering, &covered), [true, false]);
        assert_eq!(check(PerMonitor, Paused, &covered), [true, true]);
        assert_eq!(check(SpanAll, Rendering, &covered), [false, false]);
        assert_eq!(check(SpanAll, Rendering, &both), [true, true]);
        assert_eq!(paused_displays(&monitors, PerMonitor, None), [true, true]);
    }

    #[test]
    fn active_card_prefers_a_moving_display() {
        let displays = [display("D1", "a", true), display("D2", "a", false), display("D3", "b", false)];
        let name = |selected, id| active_card_display(&displays, selected, id).map(|d| d.name.as_str());
        assert_eq!(name(None, "a"), Some("D2"));
        assert_eq!(name(Some("D1"), "a"), Some("D1"));
        assert_eq!(name(None, "b"), Some("D3"));
        assert_eq!(name(None, "c"), None);
    }

    #[test]
    fn a_paused_display_keeps_its_picture_while_another_moves_on() {
        let ctx = egui::Context::default();
        let mut live = LivePreviews::default();
        live.started = true;
        let shared = Arc::clone(&live.shared);
        let send = |v| {
            shared.frames.lock().unwrap().insert("a.mp4".into(), ColorImage::filled([2, 2], Color32::from_gray(v)));
        };
        let wanted = || shared.wanted.load(Ordering::Acquire);
        let (d1, d2) = (display("D1", "a", false), display("D2", "a", false));
        let d1_paused = display("D1", "a", true);

        send(1);
        live.sync(&ctx, &[d1.clone(), d2.clone()]);
        let moving = live.picture(&d1, true).unwrap().id();
        assert_eq!(live.picture(&d2, true).unwrap().id(), moving);
        live.end_frame(&ctx);
        assert!(wanted());

        send(2);
        live.sync(&ctx, &[d1_paused.clone(), d2.clone()]);
        assert_ne!(live.picture(&d1_paused, true).unwrap().id(), moving);
        assert_eq!(live.picture(&d2, true).unwrap().id(), moving);
        live.end_frame(&ctx);
        assert!(wanted());

        // Scrolled out of view, not drawn at all, and everything paused.
        live.sync(&ctx, &[d1.clone(), d2.clone()]);
        assert_eq!(live.picture(&d1, false).unwrap().id(), moving);
        live.end_frame(&ctx);
        assert!(!wanted());
        live.end_frame(&ctx);
        assert!(!wanted());
        live.sync(&ctx, std::slice::from_ref(&d1_paused));
        live.picture(&d1_paused, true).unwrap();
        live.end_frame(&ctx);
        assert!(!wanted());

        // Frames of a wallpaper that was just replaced are dropped.
        send(3);
        live.sync(&ctx, &[Display { video: None, ..display("D1", "b", false) }]);
        assert!(live.playing.is_empty() && live.frozen.is_empty());
    }
}
