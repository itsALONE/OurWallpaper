//! Moving pictures for the Active wallpaper card and the display map.
//! Each displayed video is decoded once. A paused display keeps its last picture.

use super::*;
use crate::engine::hover_preview::{
    HOVER_PREVIEW_H, HOVER_PREVIEW_W, scale_video_frame_to_preview_rgba,
};
use crate::engine::video::VideoDecoder;
use crate::platform::win32_desktop::studio_in_view;
use eframe::egui::{ColorImage, TextureOptions};
use std::thread::JoinHandle;

const FRAME_INTERVAL: Duration = Duration::from_millis(66);
const VIEW_CHECK: Duration = Duration::from_millis(300);
const RETRY_AFTER: Duration = Duration::from_secs(60);
const MAX_CLOSING: usize = 4;

/// What one physical display shows right now.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Display {
    pub(super) name: String,
    pub(super) wallpaper: String,
    /// Set for local videos only. Everything else keeps its thumbnail.
    pub(super) video: Option<Playback>,
    pub(super) paused: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Playback {
    pub(super) path: String,
    pub(super) speed: f32,
    pub(super) trim: (f32, f32),
}

struct Shared {
    stop: AtomicBool,
    playing: AtomicBool,
    failed: AtomicBool,
    playback: Mutex<Playback>,
    frame: Mutex<Option<ColorImage>>,
}

struct Session {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    playback: Playback,
    started: Instant,
    image: Option<Arc<ColorImage>>,
    texture: Option<TextureHandle>,
}

impl Session {
    fn start(playback: Playback, ctx: &egui::Context) -> Self {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            playing: AtomicBool::new(true),
            failed: AtomicBool::new(false),
            playback: Mutex::new(playback.clone()),
            frame: Mutex::new(None),
        });
        let (state, ctx) = (Arc::clone(&shared), ctx.clone());
        let worker = std::thread::Builder::new()
            .name("ourwallpaper-live-preview".to_string())
            .spawn(move || run_worker(&state, &ctx))
            .ok();
        Self { shared, worker, playback, started: Instant::now(), image: None, texture: None }
    }

    fn stop(&mut self) -> Option<JoinHandle<()>> {
        self.shared.stop.store(true, Ordering::Release);
        self.worker.take()
    }
}

#[derive(Default)]
pub(super) struct LivePreviews {
    sessions: HashMap<String, Session>,
    /// Display name to the wallpaper and picture it stopped on.
    frozen: HashMap<String, (String, TextureHandle)>,
    closing: Vec<JoinHandle<()>>,
    drawn: bool,
}

impl LivePreviews {
    /// Call while drawing the inspector. `end_frame` pauses playback when it was not drawn.
    pub(super) fn sync(&mut self, ctx: &egui::Context, displays: &[Display]) {
        self.drawn = true;
        self.closing.retain(|worker| !worker.is_finished());

        // Freeze before taking newer frames, so the picture is the one last seen.
        self.frozen.retain(|name, (wallpaper, _)| {
            displays.iter().any(|d| d.paused && d.name == *name && d.wallpaper == *wallpaper)
        });
        for display in displays.iter().filter(|d| d.paused) {
            if !self.frozen.contains_key(&display.name)
                && let Some(image) = self.sessions.get(&display.wallpaper).and_then(|s| s.image.clone())
            {
                let texture = ctx.load_texture("studio_frozen_preview", image, TextureOptions::LINEAR);
                self.frozen.insert(display.name.clone(), (display.wallpaper.clone(), texture));
            }
        }

        let gone: Vec<String> = self.sessions.iter()
            .filter(|(id, session)| {
                let path = displays.iter().find(|d| d.wallpaper == **id)
                    .and_then(|d| d.video.as_ref()).map(|v| &v.path);
                path != Some(&session.playback.path)
                    || session.shared.failed.load(Ordering::Acquire)
                        && session.started.elapsed() >= RETRY_AFTER
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            if let Some(mut session) = self.sessions.remove(&id) {
                self.closing.extend(session.stop());
            }
        }

        for display in displays {
            let Some(video) = &display.video else { continue };
            let playing = displays.iter().any(|d| d.wallpaper == display.wallpaper && !d.paused);
            if let Some(session) = self.sessions.get_mut(&display.wallpaper) {
                session.shared.playing.store(playing, Ordering::Release);
                if session.playback != *video {
                    session.playback = video.clone();
                    *session.shared.playback.lock().unwrap_or_else(|e| e.into_inner()) = video.clone();
                }
            } else if playing && self.closing.len() < MAX_CLOSING {
                self.sessions.insert(display.wallpaper.clone(), Session::start(video.clone(), ctx));
            }
        }

        for session in self.sessions.values_mut() {
            let frame = session.shared.frame.lock().unwrap_or_else(|e| e.into_inner()).take();
            let Some(frame) = frame.map(Arc::new) else { continue };
            match &mut session.texture {
                Some(texture) => texture.set(Arc::clone(&frame), TextureOptions::LINEAR),
                None => session.texture =
                    Some(ctx.load_texture("studio_live_preview", Arc::clone(&frame), TextureOptions::LINEAR)),
            }
            session.image = Some(frame);
        }
    }

    pub(super) fn end_frame(&mut self) {
        if !std::mem::take(&mut self.drawn) {
            for session in self.sessions.values() {
                session.shared.playing.store(false, Ordering::Release);
            }
        }
    }

    pub(super) fn on_display(&self, name: &str, wallpaper: &str) -> Option<&TextureHandle> {
        match self.frozen.get(name) {
            Some((id, texture)) if id == wallpaper => Some(texture),
            _ => self.sessions.get(wallpaper)?.texture.as_ref(),
        }
    }

    /// Stop everything and hand over the workers, which hold the video files open.
    pub(super) fn take_workers(&mut self) -> Vec<JoinHandle<()>> {
        self.frozen.clear();
        let mut workers = std::mem::take(&mut self.closing);
        workers.extend(self.sessions.drain().filter_map(|(_, mut session)| session.stop()));
        workers
    }
}

impl Drop for LivePreviews {
    fn drop(&mut self) {
        // Do not hold up closing Studio. The process exit releases the files.
        drop(self.take_workers());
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
                .find(|w| w.id == id && w.kind.is_video() && !self.deleting_wallpapers.contains(&w.id))
                .map(|w| {
                    let tuning = self.local_config.effective_tuning_for(id);
                    Playback {
                        path: w.path.clone(),
                        speed: tuning.playback_speed,
                        trim: (tuning.trim_start_pct, tuning.trim_end_pct),
                    }
                });
            Display { name: m.device_name.clone(), wallpaper: id.to_owned(), video, paused }
        }).collect()
    }
}

fn run_worker(shared: &Shared, ctx: &egui::Context) {
    let mut playback = shared.playback.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let decoder = VideoDecoder::start_with_options_paused(
        playback.path.clone(), playback.speed, playback.trim.0, playback.trim.1, false, true,
    );
    let mut last_seq = 0;
    let mut last_frame = Instant::now() - FRAME_INTERVAL;
    let mut next_view_check = Instant::now();
    let mut in_view = false;

    while !shared.stop.load(Ordering::Acquire) {
        if Instant::now() >= next_view_check {
            next_view_check = Instant::now() + VIEW_CHECK;
            in_view = studio_in_view(CONTROL_PANEL_TITLE);
            let wanted = shared.playback.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if wanted != playback {
                decoder.set_playback_speed(wanted.speed);
                decoder.set_trim_and_loop(wanted.trim.0, wanted.trim.1, false);
                playback = wanted;
            }
        }
        // A paused decoder closes its reader and file, so a hidden Studio costs nothing.
        let playing = in_view && shared.playing.load(Ordering::Acquire);
        decoder.set_paused(!playing);
        if !playing {
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }
        if last_frame.elapsed() >= FRAME_INTERVAL {
            let mut image = None;
            decoder.visit_newer(&mut last_seq, |frame| {
                let mut rgba = vec![0u8; (HOVER_PREVIEW_W * HOVER_PREVIEW_H * 4) as usize];
                if scale_video_frame_to_preview_rgba(frame, HOVER_PREVIEW_W, HOVER_PREVIEW_H, &mut rgba) {
                    image = Some(ColorImage::from_rgba_unmultiplied(
                        [HOVER_PREVIEW_W as usize, HOVER_PREVIEW_H as usize], &rgba));
                }
            });
            if let Some(image) = image {
                last_frame = Instant::now();
                *shared.frame.lock().unwrap_or_else(|e| e.into_inner()) = Some(image);
                ctx.request_repaint();
            } else if decoder.last_error().is_some() {
                shared.failed.store(true, Ordering::Release);
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(14));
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
            video: Some(Playback { path: "missing.mp4".into(), speed: 1.0, trim: (0.0, 1.0) }) }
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
        let image = |v| ColorImage::filled([2, 2], Color32::from_gray(v));
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false), playing: AtomicBool::new(true), failed: AtomicBool::new(false),
            playback: Mutex::new(display("D1", "a", false).video.unwrap()),
            frame: Mutex::new(Some(image(1))),
        });
        live.sessions.insert("a".into(), Session {
            shared: Arc::clone(&shared), worker: None, started: Instant::now(),
            playback: display("D1", "a", false).video.unwrap(), image: None, texture: None,
        });
        live.sync(&ctx, &[display("D1", "a", false), display("D2", "a", false)]);
        let moving = live.on_display("D1", "a").unwrap().id();
        assert_eq!(live.on_display("D2", "a").unwrap().id(), moving);

        *shared.frame.lock().unwrap() = Some(image(2));
        live.sync(&ctx, &[display("D1", "a", true), display("D2", "a", false)]);
        assert_ne!(live.on_display("D1", "a").unwrap().id(), moving);
        assert_eq!(live.on_display("D2", "a").unwrap().id(), moving);
        assert!(shared.playing.load(Ordering::Acquire));

        live.sync(&ctx, &[display("D1", "a", true), display("D2", "a", true)]);
        assert!(!shared.playing.load(Ordering::Acquire));
        live.sync(&ctx, &[display("D1", "a", false), display("D2", "a", true)]);
        assert_eq!(live.on_display("D1", "a").unwrap().id(), moving);
        assert!(shared.playing.load(Ordering::Acquire));

        // Leaving the inspector pauses, changing wallpaper stops.
        live.end_frame();
        assert!(shared.playing.load(Ordering::Acquire));
        live.end_frame();
        assert!(!shared.playing.load(Ordering::Acquire));
        live.sync(&ctx, &[Display { video: None, ..display("D1", "b", false) }]);
        assert!(live.sessions.is_empty() && shared.stop.load(Ordering::Acquire));
    }
}
