//! Small copies of the videos already playing on the desktop, for Studio's live previews.
//! The playback decoder takes them from frames it has decoded anyway, only while Studio watches.

use super::hover_preview::{HOVER_PREVIEW_H, HOVER_PREVIEW_W};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_millis(66);
/// Lets both ends notice a closed connection while nothing is playing.
const HEARTBEAT: Duration = Duration::from_millis(500);
const MAX_WATCHERS: usize = 4;
const MAX_HEADER_BYTES: u64 = 256 * 1024;
const FRAME_BYTES: usize = (HOVER_PREVIEW_W * HOVER_PREVIEW_H * 4) as usize;

#[derive(Default)]
struct Frames {
    seq: u64,
    latest: HashMap<String, (u64, Arc<Vec<u8>>)>,
}

#[derive(Default)]
struct Hub {
    watchers: AtomicUsize,
    frames: Mutex<Frames>,
    fresh: Condvar,
}

static HUB: LazyLock<Hub> = LazyLock::new(Hub::default);

#[derive(Serialize, Deserialize)]
struct Header {
    path: String,
    /// Zero for a heartbeat.
    bytes: usize,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, Frames> {
        self.frames.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, path: &str, rgba: Vec<u8>) {
        if rgba.len() != FRAME_BYTES { return; }
        let mut frames = self.lock();
        // Checked under the lock, so nothing is stored after the last watcher left.
        if self.watchers.load(Ordering::Acquire) == 0 { return; }
        frames.seq += 1;
        let seq = frames.seq;
        frames.latest.insert(crate::config::normalize_path_key(path), (seq, Arc::new(rgba)));
        drop(frames);
        self.fresh.notify_all();
    }

    fn watch(&self) -> Option<Watcher<'_>> {
        // Every change of the count happens under this lock.
        let _frames = self.lock();
        if self.watchers.load(Ordering::Acquire) >= MAX_WATCHERS { return None; }
        self.watchers.fetch_add(1, Ordering::AcqRel);
        Some(Watcher { hub: self, seen: 0 })
    }
}

pub(crate) struct Watcher<'a> {
    hub: &'a Hub,
    seen: u64,
}

impl Watcher<'_> {
    /// Frames newer than the last call. Empty after a quiet heartbeat interval.
    fn next(&mut self) -> Vec<(String, Arc<Vec<u8>>)> {
        let seen = self.seen;
        let (frames, _) = self.hub.fresh
            .wait_timeout_while(self.hub.lock(), HEARTBEAT, |f| f.seq <= seen)
            .unwrap_or_else(|e| e.into_inner());
        self.seen = frames.seq;
        frames.latest.iter()
            .filter(|(_, (seq, _))| *seq > seen)
            .map(|(path, (_, rgba))| (path.clone(), Arc::clone(rgba)))
            .collect()
    }

    /// Send frames until the other side closes the connection.
    pub(crate) fn stream(mut self, out: &mut impl Write) -> std::io::Result<()> {
        loop {
            let frames = self.next();
            if frames.is_empty() {
                write_frame(out, "", &[])?;
            }
            for (path, rgba) in frames {
                write_frame(out, &path, &rgba)?;
            }
            out.flush()?;
        }
    }
}

impl Drop for Watcher<'_> {
    fn drop(&mut self) {
        let mut frames = self.hub.lock();
        if self.hub.watchers.fetch_sub(1, Ordering::AcqRel) == 1 {
            frames.latest = HashMap::new();
        }
    }
}

pub(crate) fn watch() -> Option<Watcher<'static>> {
    HUB.watch()
}

/// Whether the decoder should copy its next frame. Costs one atomic load while nobody watches.
pub(crate) fn due(last: &mut Option<Instant>) -> bool {
    if HUB.watchers.load(Ordering::Acquire) == 0 || last.is_some_and(|t| t.elapsed() < INTERVAL) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

pub(crate) fn publish(path: &str, rgba: Vec<u8>) {
    HUB.publish(path, rgba);
}

/// Drop the picture of a video that is no longer playing on any display.
pub(crate) fn forget(path: &str) {
    HUB.lock().latest.remove(&crate::config::normalize_path_key(path));
}

fn write_frame(out: &mut impl Write, path: &str, rgba: &[u8]) -> std::io::Result<()> {
    let header = serde_json::to_string(&Header { path: path.into(), bytes: rgba.len() })?;
    out.write_all(header.as_bytes())?;
    out.write_all(b"\n")?;
    out.write_all(rgba)
}

/// The next frame and its path key, or `None` for a heartbeat.
pub(crate) fn read_frame(input: &mut impl BufRead) -> anyhow::Result<Option<(String, Vec<u8>)>> {
    let mut line = Vec::new();
    input.by_ref().take(MAX_HEADER_BYTES).read_until(b'\n', &mut line)?;
    anyhow::ensure!(line.ends_with(b"\n"), "Preview stream ended");
    let header: Header = serde_json::from_slice(&line)?;
    if header.bytes == 0 { return Ok(None); }
    anyhow::ensure!(header.bytes == FRAME_BYTES, "Unexpected preview size");
    let mut rgba = vec![0; FRAME_BYTES];
    input.read_exact(&mut rgba)?;
    Ok(Some((header.path, rgba)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_kept_only_while_watched() {
        let hub = Hub::default();
        hub.publish("a.mp4", vec![1; FRAME_BYTES]);
        assert!(hub.lock().latest.is_empty());

        let mut first = hub.watch().unwrap();
        let second = hub.watch().unwrap();
        hub.publish("a.mp4", vec![1; FRAME_BYTES]);
        hub.publish("a.mp4", vec![2; FRAME_BYTES]);
        hub.publish("b.mp4", vec![3; FRAME_BYTES]);
        hub.publish("broken.mp4", vec![3; 8]);
        let mut got: Vec<u8> = first.next().iter().map(|(_, rgba)| rgba[0]).collect();
        got.sort_unstable();
        assert_eq!(got, [2, 3]);
        assert!(first.next().is_empty());

        drop(second);
        assert_eq!(hub.lock().latest.len(), 2);
        drop(first);
        assert!(hub.lock().latest.is_empty());
    }

    #[test]
    fn watcher_count_is_bounded() {
        let hub = Hub::default();
        let all: Vec<_> = (0..MAX_WATCHERS).map(|_| hub.watch().unwrap()).collect();
        assert!(hub.watch().is_none());
        drop(all);
        assert!(hub.watch().is_some());
    }

    #[test]
    fn stream_round_trips_and_rejects_bad_input() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, "", &[]).unwrap();
        write_frame(&mut bytes, "c:/ä b.mp4", &vec![7; FRAME_BYTES]).unwrap();
        let mut input = bytes.as_slice();
        assert!(read_frame(&mut input).unwrap().is_none());
        let (path, rgba) = read_frame(&mut input).unwrap().unwrap();
        assert_eq!((path.as_str(), rgba.len(), rgba[0]), ("c:/ä b.mp4", FRAME_BYTES, 7));
        assert!(read_frame(&mut input).is_err());
        assert!(read_frame(&mut &b"{\"path\":\"a\",\"bytes\":99}\n"[..]).is_err());
    }
}
