//! Local wall-clock scheduling and daemon-thread shortcut ownership.
use crate::{config::DEFAULT_WALLPAPER_ID, tray::TrayAction};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use windows::Win32::{System::SystemInformation::GetLocalTime, UI::Input::KeyboardAndMouse::*};

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transition {
    Off,
    Fast,
    #[default]
    Smooth,
    Cinematic,
}
impl Transition {
    pub fn millis(self) -> u64 {
        match self {
            Self::Off => 0,
            Self::Fast => 400,
            Self::Smooth => 800,
            Self::Cinematic => 1400,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Period {
    pub start: u16,
    pub wallpaper: String,
    pub override_color: bool,
    pub color: [u8; 3],
}
impl Default for Period {
    fn default() -> Self {
        Self {
            start: 360,
            wallpaper: DEFAULT_WALLPAPER_ID.into(),
            override_color: false,
            color: [255; 3],
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Schedule {
    pub enabled: bool,
    pub day: Period,
    pub night: Period,
    pub monitor: Option<String>,
    pub dim_percent: u8,
}
impl Default for Schedule {
    fn default() -> Self {
        Self {
            enabled: false,
            day: Period::default(),
            night: Period {
                start: 1080,
                color: [185, 211, 255],
                ..Default::default()
            },
            monitor: None,
            dim_percent: 0,
        }
    }
}
impl Schedule {
    pub fn night_at(&self, minute: u16) -> Option<bool> {
        let (day, night) = (self.day.start, self.night.start);
        if !self.enabled || day == night || day >= 1440 || night >= 1440 {
            return None;
        }
        Some(if day < night {
            minute < day || minute >= night
        } else {
            (night..day).contains(&minute)
        })
    }
    pub fn period(&self, night: bool) -> &Period {
        if night { &self.night } else { &self.day }
    }
    pub fn applies(&self, name: &str) -> bool {
        self.monitor
            .as_deref()
            .is_none_or(|m| m == name && name != "SpanAll")
    }
}

#[derive(Default)]
pub struct ScheduleTimer {
    next: Option<Instant>,
    // The date of the last boundary matters after a full day of sleep.
    last: Option<((u16, u16, u16), bool)>,
}
impl ScheduleTimer {
    pub fn invalidate(&mut self) {
        *self = Self::default()
    }
    pub fn check(&mut self, schedule: &Schedule, force: bool) -> Option<bool> {
        let now = Instant::now();
        if !schedule.enabled || (!force && self.next.is_some_and(|t| now < t)) {
            return None;
        }
        self.next = Some(now + Duration::from_secs(2));
        self.at(schedule, unsafe { GetLocalTime() })
    }
    fn at(
        &mut self,
        schedule: &Schedule,
        t: windows::Win32::Foundation::SYSTEMTIME,
    ) -> Option<bool> {
        let minute = t.wHour * 60 + t.wMinute;
        let night = schedule.night_at(minute)?;
        // Normalize the segment crossing midnight to the following calendar day.
        let mut date = (t.wYear, t.wMonth, t.wDay);
        if minute >= schedule.day.start.max(schedule.night.start) {
            let (y, m, d) = date;
            let leap = y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
            let days = match m {
                2 => 28 + u16::from(leap),
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            date = if d < days {
                (y, m, d + 1)
            } else if m < 12 {
                (y, m + 1, 1)
            } else {
                (y + 1, 1, 1)
            };
        }
        let key = (date, night);
        (self.last.replace(key) != Some(key)).then_some(night)
    }
    pub fn retry(&mut self) {
        self.last = None;
        self.next = Some(Instant::now() + Duration::from_secs(30));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shortcuts {
    pub enabled: bool,
    pub keys: [char; 3],
}
impl Default for Shortcuts {
    fn default() -> Self {
        Self {
            enabled: false,
            keys: ['P', 'N', 'W'],
        }
    }
}
pub const ACTIONS: [&str; 3] = ["Pause / Resume", "Next Wallpaper", "Toggle Widgets"];
fn parse_key(ch: char) -> Option<u32> {
    ch.is_ascii_alphanumeric()
        .then(|| u32::from(ch.to_ascii_uppercase()))
}
const BASE: i32 = 0x4f20;
thread_local! {static PENDING:std::cell::Cell<u8>=const{std::cell::Cell::new(0)};}
pub fn receive(id: usize) -> bool {
    let n = id.wrapping_sub(BASE as usize);
    if n >= 3 {
        return false;
    }
    PENDING.with(|p| p.set(p.get() | 1 << n));
    true
}
#[derive(Default)]
pub struct Registrations {
    active: [bool; 3],
    pub issues: [bool; 3],
}
impl Registrations {
    pub fn install(&mut self, shortcuts: Shortcuts) {
        self.clear();
        self.issues = [false; 3];
        if !shortcuts.enabled {
            return;
        }
        self.issues = register(shortcuts.keys, |i, vk| {
            // Register and unregister on the daemon's Win32 message thread only.
            self.active[i] = unsafe {
                RegisterHotKey(
                    None,
                    BASE + i as i32,
                    MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                    vk,
                )
            }
            .is_ok();
            self.active[i]
        });
    }
    fn clear(&mut self) {
        for (i, active) in self.active.iter_mut().enumerate() {
            if std::mem::take(active) {
                let _ = unsafe { UnregisterHotKey(None, BASE + i as i32) };
            }
        }
        PENDING.with(|p| p.set(0));
    }
    pub fn drain(&self, actions: &mut Vec<TrayAction>) {
        let bits = PENDING.with(|p| p.replace(0));
        for (i, a) in [
            TrayAction::TogglePause,
            TrayAction::NextWallpaper,
            TrayAction::ToggleWidgets,
        ]
        .into_iter()
        .enumerate()
        {
            if self.active[i] && bits & (1 << i) != 0 {
                actions.push(a)
            }
        }
    }
}
impl Drop for Registrations {
    fn drop(&mut self) {
        self.clear()
    }
}
fn register(keys: [char; 3], mut acquire: impl FnMut(usize, u32) -> bool) -> [bool; 3] {
    let keys = keys.map(parse_key);
    std::array::from_fn(|i| match keys[i] {
        None => true,
        Some(vk) => keys[..i].contains(&Some(vk)) || !acquire(i, vk),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schedule_includes_start_excludes_end() {
        let mut s = Schedule {
            enabled: true,
            ..Default::default()
        };
        for t in [0, 359, 360, 1079, 1080, 1439] {
            assert_eq!(s.night_at(t), Some(!(360..1080).contains(&t)));
        }
        std::mem::swap(&mut s.day, &mut s.night);
        for t in 0..1440 {
            assert_eq!(s.night_at(t), Some((360..1080).contains(&t)))
        }
        s.day.start = s.night.start;
        assert_eq!(s.night_at(0), None);
    }
    #[test]
    fn disconnected_target_never_falls_back_to_all() {
        let s = Schedule {
            monitor: Some("Left".into()),
            ..Default::default()
        };
        assert!(s.applies("Left"));
        assert!(!s.applies("Right"));
        assert!(!s.applies("SpanAll"));
    }
    #[test]
    fn invalid_duplicate_and_busy_keys_are_not_claimed() {
        let mut tried = vec![];
        let issues = register(['p', 'P', 'ش'], |_, vk| {
            tried.push(vk);
            true
        });
        assert_eq!(tried, [80]);
        assert_eq!(issues, [false, true, true]);
        assert_eq!(
            register(['1', '2', '3'], |i, _| i != 1),
            [false, true, false]
        );
        assert!(!receive(0));
    }
    #[test]
    fn midnight_does_not_override_manual_changes_but_wake_after_a_day_does() {
        let mut timer = ScheduleTimer::default();
        let schedule = Schedule {
            enabled: true,
            ..Default::default()
        };
        let time = |m, d, h| windows::Win32::Foundation::SYSTEMTIME {
            wYear: 2028,
            wMonth: m,
            wDay: d,
            wHour: h,
            ..Default::default()
        };
        assert_eq!(timer.at(&schedule, time(2, 29, 23)), Some(true));
        assert_eq!(timer.at(&schedule, time(3, 1, 0)), None);
        assert_eq!(timer.at(&schedule, time(3, 1, 6)), Some(false));
        assert_eq!(timer.at(&schedule, time(3, 2, 6)), Some(false));
        assert_eq!(timer.at(&schedule, time(3, 2, 18)), Some(true));
    }

    #[test]
    fn legacy_and_partial_settings_keep_existing_values() {
        let mut c: crate::config::AppConfig =
            toml::from_str("fps_cap = 45\n[clock]\nenabled = true").unwrap();
        assert_eq!(c.fps_cap, 45);
        assert!(c.clock.enabled);
        assert_eq!(c.transition, Transition::Smooth);
        assert!(!c.schedule.enabled && !c.stats.enabled && !c.shortcuts.enabled);
        c.schedule.enabled = true;
        c.stats.enabled = true;
        c.shortcuts.enabled = true;
        c.schedule.monitor = Some("Test".into());
        let d: crate::config::AppConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(c.schedule, d.schedule);
        assert_eq!(c.shortcuts, d.shortcuts);
        assert_eq!(c.stats, d.stats);
        let p: Schedule = toml::from_str("[night]\nstart=1234").unwrap();
        assert_eq!(p.day.start, 360);
        assert!(!p.night.override_color);
    }
}
