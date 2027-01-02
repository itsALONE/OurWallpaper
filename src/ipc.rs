use crate::config::AppConfig;
use crate::platform::win32_desktop::{DesktopAttachMode, MonitorDesc};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Hard ceiling for any single JSON-line IPC payload so malformed/hostile local traffic cannot exhaust RAM.
const MAX_IPC_LINE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEndpoint {
    pub port: u16,
    pub pid: u32,
    pub token: String,
    #[serde(default)]
    pub build_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineRunState {
    Rendering,
    Paused,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonTelemetry {
    pub ram_mb: f64,
    pub fps: f32,
    pub state: EngineRunState,
    pub pause_reason: String,
    pub active_wallpaper: String,
    pub vram_mode: String,
    pub attach_mode: DesktopAttachMode,
    pub monitors: Vec<MonitorDesc>,
    /// Actual renderer choices, including runtime fallbacks. Never persisted.
    #[serde(default)]
    pub displayed_wallpapers: Vec<(String, String)>,
    /// Per-monitor device names (e.g. `\\.\DISPLAY1`) currently occluded/paused by an app or game.
    #[serde(default)]
    pub paused_monitors: Vec<String>,
    #[serde(default)]
    pub video_frames_rendered: u64,
    #[serde(default)]
    pub shader_frames_rendered: u64,
    #[serde(default)]
    pub build_id: String,
    #[serde(default)]
    pub shortcut_issues: [bool; 3],
    #[serde(default)]
    pub widgets_hidden: bool,
    #[serde(default)]
    pub schedule_status: String,
    #[serde(default)]
    pub hud_text: Option<String>,
    pub last_error: Option<String>,
    pub start_with_windows: bool,
    pub config: AppConfig,
}

fn default_true() -> bool {
    true
}

/// Identifies which tray-controlled auto-pause rules were explicitly edited in an `UpdateConfig`
/// push so a stale Studio snapshot never overwrites changes toggled from the System Tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseRulesMask {
    #[serde(default = "default_true")]
    pub pause_mode: bool,
    #[serde(default = "default_true")]
    pub keep_other_displays: bool,
}

impl Default for PauseRulesMask {
    fn default() -> Self {
        Self {
            pause_mode: true,
            keep_other_displays: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    OpenUi,
    GetStatus,
    GetHudStatus,
    /// Keeps the connection open: `Ok`, then small frames of the playing videos.
    WatchPreviews,
    SetWallpaper {
        monitor: Option<String>,
        wallpaper_id: String,
    },
    NextWallpaper,
    CyclePlaylistNow,
    ToggleWidgets,
    ToggleFavorite {
        wallpaper_id: String,
    },
    TogglePause,
    SetPaused {
        paused: bool,
    },
    PreviewFraming {
        wallpaper_id: String,
        framing: crate::config::Framing,
    },
    UpdateConfig {
        config: Box<AppConfig>,
        #[serde(default)]
        pause_rules: PauseRulesMask,
    },
    SetStartWithWindows {
        enabled: bool,
    },
    ImportVideo {
        name: String,
        path: String,
        from_youtube: bool,
        #[serde(default)]
        source_label: Option<String>,
        #[serde(default)]
        kind: Option<crate::config::CustomWallpaperKind>,
        #[serde(default)]
        monitor: Option<String>,
        apply: bool,
    },
    RenameCustomWallpaper {
        id: String,
        new_name: String,
    },
    RemoveCustomWallpaper {
        id: String,
        #[serde(default)]
        delete_file: bool,
        #[serde(default)]
        use_recycle_bin: bool,
    },
    SyncStaticFrame {
        #[serde(default)]
        wallpaper_id: Option<String>,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok,
    Status { telemetry: Box<DaemonTelemetry> },
    Imported { id: String, message: String },
    Error { message: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    token: String,
    request: IpcRequest,
}

pub struct InboundIpcCommand {
    pub request: IpcRequest,
    pub reply_tx: Sender<IpcResponse>,
}

pub fn endpoint_file_path() -> PathBuf {
    crate::config::app_data_dir().join("ipc.json")
}

/// Unique build fingerprint derived from version + current executable size & modified timestamp
/// so launching a newly built `ourwallpaper.exe` cleanly replaces an outdated running daemon.
pub fn current_build_id() -> String {
    let ver = env!("CARGO_PKG_VERSION");
    let exe_sig = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| {
            let secs = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}-{secs}", m.len())
        })
        .unwrap_or_else(|| "unknown".to_string());
    format!("{ver}:{exe_sig}")
}

pub fn read_running_endpoint() -> Option<IpcEndpoint> {
    let raw = crate::engine::local_files::read_small(&endpoint_file_path(), 4096).ok()?;
    serde_json::from_slice::<IpcEndpoint>(&raw).ok()
}

fn generate_token() -> String {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    let mut bytes = [0u8; 32];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        let mut hex = String::with_capacity(64);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        return hex;
    }

    // Defensive fallback if BCryptGenRandom ever fails on an unusual host.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    format!("{:032x}{:08x}", nanos, pid)
}

/// Start the daemon's local TCP IPC server on `127.0.0.1:0` and write discovery metadata to `%APPDATA%\OurWallpaper\ipc.json`.
pub struct IpcServer {
    pub rx: Receiver<InboundIpcCommand>,
    endpoint_path: PathBuf,
    port: u16,
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl IpcServer {
    pub fn start() -> Result<Self> {
        let listener =
            TcpListener::bind("127.0.0.1:0").context("Failed to bind local IPC listener")?;
        let port = listener.local_addr()?.port();
        let token = generate_token();
        let endpoint = IpcEndpoint {
            port,
            pid: std::process::id(),
            token: token.clone(),
            build_id: current_build_id(),
        };

        let endpoint_path = endpoint_file_path();
        if let Some(parent) = endpoint_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let json = serde_json::to_string_pretty(&endpoint)?;
        crate::config::atomic_write_text(&endpoint_path, &json)?;

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (rx, worker) = spawn_ipc_listener(listener, token, Arc::clone(&stop))?;
        log::info!("IPC listener bound on 127.0.0.1:{port}");
        Ok(Self {
            rx,
            endpoint_path,
            port,
            stop,
            worker: Some(worker),
        })
    }
}

struct ActiveConnGuard(Arc<AtomicUsize>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn spawn_ipc_listener(
    listener: TcpListener,
    token: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> Result<(Receiver<InboundIpcCommand>, std::thread::JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel::<InboundIpcCommand>();
    let token = Arc::new(token);
    let active = Arc::new(AtomicUsize::new(0));

    let handle = std::thread::Builder::new()
        .name("ourwallpaper-ipc".to_string())
        .spawn(move || {
            // Blocking accept() guarantees 0 wakeups/sec when idle (`IpcServer::drop` self-connects
            // to unblock cleanly). Each connection runs on a short-lived worker thread so stalled
            // or slow clients never head-of-line block the UI / tray / CLI.
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_IPC_CONNECTIONS {
                            active.fetch_sub(1, Ordering::AcqRel);
                            reject_busy(stream);
                            continue;
                        }
                        let tx_c = tx.clone();
                        let token_c = Arc::clone(&token);
                        let guard = ActiveConnGuard(Arc::clone(&active));
                        let spawned = std::thread::Builder::new()
                            .name("ourwallpaper-ipc-conn".to_string())
                            .spawn(move || {
                                let _conn_guard = guard;
                                handle_ipc_connection(stream, &token_c, &tx_c);
                            });
                        if spawned.is_err() {
                            // `_conn_guard` was not moved into a running thread, already dropped on Err.
                        }
                    }
                    Err(_) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        })
        .context("Failed to spawn IPC listener thread")?;

    Ok((rx, handle))
}

const MAX_CONCURRENT_IPC_CONNECTIONS: usize = 16;

fn bounded_reply(encoded: &str) -> &str {
    if encoded.len() as u64 >= MAX_IPC_LINE_BYTES {
        r#"{"type":"error","message":"Response exceeds IPC size limit"}"#
    } else {
        encoded
    }
}

fn reject_busy(mut stream: TcpStream) {
    // At capacity, never block the accept loop or allocate another worker.
    if stream.set_nonblocking(true).is_err() {
        return;
    }
    if let Ok(encoded) = serde_json::to_string(&IpcResponse::Error {
        message: "Daemon IPC is busy; please retry".to_string(),
    }) {
        let _ = stream.write_all(encoded.as_bytes());
        let _ = stream.write_all(b"\n");
        let _ = stream.flush();
    }
}

// A peer can disconnect after writing valid JSON but before completing the frame.
#[cfg(test)]
fn read_ipc_frame(input: impl Read) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut reader = BufReader::new(input.take(MAX_IPC_LINE_BYTES));
    reader.read_until(b'\n', &mut raw)?;
    if !raw.ends_with(b"\n") {
        if raw.len() as u64 == MAX_IPC_LINE_BYTES {
            bail!("IPC message exceeded safety size limit");
        }
        bail!("IPC connection closed before completing the message");
    }
    Ok(raw)
}

/// Read one newline-delimited IPC frame under a strict total wall-clock deadline so a local
/// slow-loris peer trickling 1 byte every 2 seconds cannot pin a worker thread indefinitely.
fn read_ipc_frame_with_deadline(stream: &TcpStream, total_timeout: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + total_timeout;
    let max_len = MAX_IPC_LINE_BYTES as usize;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut reader = stream;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("IPC frame timed out before completing the message");
        }
        let _ = stream.set_read_timeout(Some(remaining));

        let cap = max_len.saturating_sub(raw.len()).min(buf.len());
        if cap == 0 {
            bail!("IPC message exceeded safety size limit");
        }
        match reader.read(&mut buf[..cap]) {
            Ok(0) => bail!("IPC connection closed before completing the message"),
            Ok(n) => {
                if let Some(nl_pos) = buf[..n].iter().position(|&b| b == b'\n') {
                    raw.extend_from_slice(&buf[..=nl_pos]);
                    return Ok(raw);
                }
                raw.extend_from_slice(&buf[..n]);
                if raw.len() >= max_len {
                    bail!("IPC message exceeded safety size limit");
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
}

fn handle_ipc_connection(
    mut stream: TcpStream,
    token: &str,
    tx: &Sender<InboundIpcCommand>,
) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let raw = match read_ipc_frame_with_deadline(&stream, Duration::from_secs(3)) {
        Ok(raw) => raw,
        Err(err) => {
            let response = IpcResponse::Error { message: err.to_string() };
            let _ = writeln!(stream, "{}", serde_json::to_string(&response).unwrap_or_default());
            return;
        }
    };

    let response = match std::str::from_utf8(&raw) {
        Err(_) => IpcResponse::Error {
            message: "Malformed IPC request: payload is not valid UTF-8".to_string(),
        },
        Ok(line) if line.trim().is_empty() => return,
        Ok(line) => match serde_json::from_str::<Envelope>(line) {
            Ok(env) if constant_time_eq(env.token.as_bytes(), token.as_bytes()) => {
                // Served here, the render loop never sees preview traffic.
                if matches!(env.request, IpcRequest::WatchPreviews)
                    && let Some(watcher) = crate::engine::live_frames::watch()
                {
                    let ok = serde_json::to_string(&IpcResponse::Ok).unwrap_or_default();
                    if writeln!(stream, "{ok}").is_ok() {
                        let _ = watcher.stream(&mut stream);
                    }
                    return;
                }
                let reply_timeout = match &env.request {
                    IpcRequest::RemoveCustomWallpaper { .. } | IpcRequest::SyncStaticFrame { .. } => {
                        Duration::from_secs(25)
                    }
                    _ => Duration::from_secs(8),
                };
                let (reply_tx, reply_rx) = mpsc::channel();
                if tx
                    .send(InboundIpcCommand {
                        request: env.request,
                        reply_tx,
                    })
                    .is_err()
                {
                    return;
                }
                reply_rx
                    .recv_timeout(reply_timeout)
                    .unwrap_or_else(|_| IpcResponse::Error {
                        message: "Daemon timed out handling IPC request".to_string(),
                    })
            }
            Ok(_) => IpcResponse::Error {
                message: "Invalid IPC auth token".to_string(),
            },
            Err(err) => IpcResponse::Error {
                message: format!("Malformed IPC request: {err}"),
            },
        },
    };

    if let Ok(encoded) = serde_json::to_string(&response) {
        let _ = stream.write_all(bounded_reply(&encoded).as_bytes());
        let _ = stream.write_all(b"\n");
        let _ = stream.flush();
    }
}

/// Compare auth tokens without early-exit timing differences.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(60),
        );
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        // Only remove ipc.json if it still belongs to THIS daemon PID so a shutting-down
        // daemon never deletes a newly launched successor daemon's discovery file.
        let owned_by_self = read_running_endpoint()
            .is_none_or(|ep| ep.pid == std::process::id());
        if owned_by_self {
            let _ = std::fs::remove_file(&self.endpoint_path);
        }
    }
}

/// Send a synchronous request from a background client worker to the running daemon.
pub fn send_request(request: IpcRequest) -> Result<IpcResponse> {
    send_request_with_timeout(request, Duration::from_secs(8))
}

/// Receive live preview frames as path key and RGBA until `keep` says stop.
/// `keep` runs at least twice a second, also when no video is playing.
pub fn watch_previews(
    mut keep: impl FnMut() -> bool,
    mut on_frame: impl FnMut(String, Vec<u8>),
) -> Result<()> {
    let mut input = BufReader::new(open_request(IpcRequest::WatchPreviews, Duration::from_secs(3))?);
    let mut reply = Vec::new();
    input.by_ref().take(4096).read_until(b'\n', &mut reply)?;
    // An older engine answers with an error.
    if !matches!(serde_json::from_slice(&reply)?, IpcResponse::Ok) {
        bail!("The wallpaper engine does not offer live previews");
    }
    while keep() {
        if let Some((path, rgba)) = crate::engine::live_frames::read_frame(&mut input)? {
            on_frame(path, rgba);
        }
    }
    Ok(())
}

/// Send a synchronous IPC request with a custom read timeout (used for heavy Recycle Bin deletes).
pub fn send_request_with_timeout(
    request: IpcRequest,
    read_timeout: Duration,
) -> Result<IpcResponse> {
    let stream = open_request(request, read_timeout)?;
    let raw_reply =
        read_ipc_frame_with_deadline(&stream, read_timeout).context("Reading daemon IPC response")?;
    let reply_line =
        std::str::from_utf8(&raw_reply).context("Daemon IPC response is not valid UTF-8")?;

    let response: IpcResponse =
        serde_json::from_str(reply_line).context("Failed to decode daemon IPC response")?;
    Ok(response)
}

fn open_request(request: IpcRequest, read_timeout: Duration) -> Result<TcpStream> {
    let path = endpoint_file_path();
    let raw = String::from_utf8(crate::engine::local_files::read_small(&path, 4096)?)
        .with_context(|| format!("OurWallpaper daemon is not reachable ({})", path.display()))?;
    let endpoint: IpcEndpoint =
        serde_json::from_str(&raw).context("Corrupted ipc.json endpoint file")?;

    let addr: SocketAddr = format!("127.0.0.1:{}", endpoint.port).parse()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800))
        .context("Failed to connect to OurWallpaper daemon IPC port")?;
    let _ = stream.set_read_timeout(Some(read_timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let env = Envelope {
        token: endpoint.token,
        request,
    };
    let line = serde_json::to_string(&env)?;
    if line.len() as u64 >= MAX_IPC_LINE_BYTES {
        bail!("Request exceeds the IPC message limit");
    }
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_budget_reserves_space_for_newline() {
        let line = "x".repeat(MAX_IPC_LINE_BYTES as usize);
        assert_eq!(bounded_reply(&line[1..]), &line[1..]);
        assert!(matches!(
            serde_json::from_str::<IpcResponse>(bounded_reply(&line)),
            Ok(IpcResponse::Error { .. })
        ));
    }

    fn send_raw(port: u16, payload: &[u8]) -> Option<String> {
        let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(4)));
        s.write_all(payload).ok()?;
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).ok()?;
        Some(line)
    }

    #[test]
    fn disconnected_frames_need_the_terminating_newline() {
        assert!(read_ipc_frame(br#"{"type":"ok"}"#.as_slice()).is_err());
        assert!(read_ipc_frame(&b""[..]).is_err());
        let mut line = vec![b' '; MAX_IPC_LINE_BYTES as usize];
        assert!(read_ipc_frame(line.as_slice()).is_err());
        *line.last_mut().unwrap() = b'\n';
        assert_eq!(read_ipc_frame(line.as_slice()).unwrap(), line);
    }

    #[test]
    fn consecutive_clock_updates_reach_the_same_daemon_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (rx, worker) = spawn_ipc_listener(listener, "test".into(), stop.clone()).unwrap();
        let handler = std::thread::spawn(move || {
            let mut live = AppConfig::default();
            let mut states = Vec::new();
            for _ in 0..3 {
                let cmd = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let IpcRequest::UpdateConfig { config, .. } = cmd.request else { panic!("expected settings") };
                crate::daemon::merge_ui_settings(&mut live, *config);
                states.push(live.clock);
                cmd.reply_tx.send(IpcResponse::Ok).unwrap();
            }
            states
        });
        let mut expected = Vec::new();
        let mut panel = AppConfig::default();
        for (enabled, offset) in [(true, 0), (true, 15), (false, 15)] {
            panel.clock.enabled = enabled;
            panel.clock.offset_x = offset;
            expected.push(panel.clock);
            let mut message = serde_json::to_vec(&Envelope {
                token: "test".into(),
                request: IpcRequest::UpdateConfig {
                    config: Box::new(panel.clone()),
                    pause_rules: PauseRulesMask::default(),
                },
            }).unwrap();
            message.push(b'\n');
            let reply = send_raw(port, &message).unwrap();
            assert!(matches!(serde_json::from_str(&reply), Ok(IpcResponse::Ok)));
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", port));
        worker.join().unwrap();
        assert_eq!(handler.join().unwrap(), expected);
    }

    #[test]
    fn stalled_half_open_clients_never_block_valid_ipc_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (rx, worker) = spawn_ipc_listener(listener, "tok".to_string(), Arc::clone(&stop)).unwrap();

        // Fake daemon loop answering every request with Ok.
        std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                let _ = cmd.reply_tx.send(IpcResponse::Ok);
            }
        });

        // 4 hostile clients that send partial bytes and then hang forever (never '\n').
        let mut stallers = Vec::new();
        for _ in 0..4 {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.write_all(b"{\"token\":\"slow").unwrap();
            stallers.push(s);
        }

        let t0 = std::time::Instant::now();
        for _ in 0..10 {
            let reply = send_raw(port, b"{\"token\":\"tok\",\"request\":{\"type\":\"ping\"}}\n")
                .expect("valid ping must get a reply");
            assert!(reply.contains("\"ok\""), "unexpected reply: {reply}");
        }
        assert!(
            t0.elapsed() < Duration::from_millis(1500),
            "valid requests were head-of-line blocked by stalled sockets: {:?}",
            t0.elapsed()
        );

        // Garbage, non-UTF-8, and wrong-token payloads get clean error replies (no panic / hang).
        let garbage = send_raw(port, b"{not json\n").unwrap();
        assert!(garbage.contains("Malformed"));
        let non_utf8 = send_raw(port, &[0xFF, 0xFE, 0x00, b'\n']).unwrap();
        assert!(non_utf8.contains("UTF-8"));
        let wrong = send_raw(port, b"{\"token\":\"nope\",\"request\":{\"type\":\"ping\"}}\n").unwrap();
        assert!(wrong.contains("Invalid IPC auth token"));
        drop(stallers);
        stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", port));
        worker.join().unwrap();
    }

    #[test]
    fn slow_loris_drip_times_out_within_total_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let client_thread = std::thread::spawn(move || {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            for _ in 0..20 {
                if c.write_all(b"a").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        });
        let (server_stream, _) = listener.accept().unwrap();
        let t0 = Instant::now();
        let res = read_ipc_frame_with_deadline(&server_stream, Duration::from_millis(350));
        let elapsed = t0.elapsed();
        assert!(res.is_err(), "slow-loris stream must fail on total deadline");
        assert!(
            elapsed < Duration::from_millis(900),
            "total deadline took too long: {elapsed:?}"
        );
        drop(server_stream);
        let _ = client_thread.join();
    }

    #[test]
    fn preview_frames_bypass_the_daemon_loop() {
        use crate::engine::hover_preview::{HOVER_PREVIEW_H, HOVER_PREVIEW_W};
        use crate::engine::live_frames::{publish, read_frame};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Nobody answers `rx`, as if the render loop were busy.
        let (_rx, worker) = spawn_ipc_listener(listener, "tok".into(), Arc::clone(&stop)).unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        s.write_all(b"{\"token\":\"tok\",\"request\":{\"type\":\"watch_previews\"}}\n").unwrap();
        let mut input = BufReader::new(s);
        let mut reply = String::new();
        input.read_line(&mut reply).unwrap();
        assert!(matches!(serde_json::from_str(&reply), Ok(IpcResponse::Ok)));
        publish("C:/clip.mp4", vec![9; (HOVER_PREVIEW_W * HOVER_PREVIEW_H * 4) as usize]);
        let frame = (0..4).find_map(|_| read_frame(&mut input).unwrap());
        assert_eq!(frame.map(|(path, rgba)| (path, rgba[0])), Some(("c:\\clip.mp4".into(), 9)));
        stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", port));
        worker.join().unwrap();
    }

    #[test]
    fn constant_time_token_compare_is_exact() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn generate_token_uses_bcrypt_entropy_and_produces_unique_64_hex() {
        let t1 = generate_token();
        let t2 = generate_token();
        assert_eq!(t1.len(), 64);
        assert_eq!(t2.len(), 64);
        assert!(t1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(t2.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(t1, t2, "Consecutive BCryptGenRandom tokens must differ");
    }
}
