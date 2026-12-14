use crate::config::AppConfig;
use crate::platform::win32_desktop::{DesktopAttachMode, MonitorDesc};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    #[serde(default)]
    pub video_frames_rendered: u64,
    #[serde(default)]
    pub shader_frames_rendered: u64,
    #[serde(default)]
    pub build_id: String,
    pub last_error: Option<String>,
    pub start_with_windows: bool,
    pub config: AppConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    OpenUi,
    GetStatus,
    SetWallpaper {
        monitor: Option<String>,
        wallpaper_id: String,
    },
    NextWallpaper,
    TogglePause,
    SetPaused {
        paused: bool,
    },
    UpdateConfig {
        config: AppConfig,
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
    RemoveCustomWallpaper {
        id: String,
        #[serde(default)]
        delete_file: bool,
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
    let raw = std::fs::read_to_string(endpoint_file_path()).ok()?;
    serde_json::from_str::<IpcEndpoint>(&raw).ok()
}

fn generate_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    format!("{:016x}-{:08x}", nanos, pid)
}

/// Start the daemon's local TCP IPC server on `127.0.0.1:0` and write discovery metadata to `%APPDATA%\OurWallpaper\ipc.json`.
pub struct IpcServer {
    pub rx: Receiver<InboundIpcCommand>,
    endpoint_path: PathBuf,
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

        let (tx, rx) = mpsc::channel::<InboundIpcCommand>();

        std::thread::Builder::new()
            .name("ourwallpaper-ipc".to_string())
            .spawn(move || {
                for incoming in listener.incoming() {
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

                    let mut line = String::new();
                    let read_ok = {
                        let limited = (&stream).take(MAX_IPC_LINE_BYTES);
                        let mut reader = BufReader::new(limited);
                        reader.read_line(&mut line).is_ok()
                    };
                    if !read_ok || line.trim().is_empty() || line.len() as u64 >= MAX_IPC_LINE_BYTES
                    {
                        continue;
                    }

                    let response = match serde_json::from_str::<Envelope>(&line) {
                        Ok(env) if env.token == token => {
                            let (reply_tx, reply_rx) = mpsc::channel();
                            if tx
                                .send(InboundIpcCommand {
                                    request: env.request,
                                    reply_tx,
                                })
                                .is_ok()
                            {
                                reply_rx
                                    .recv_timeout(Duration::from_secs(7))
                                    .unwrap_or_else(|_| IpcResponse::Error {
                                        message: "Daemon timed out handling IPC request".to_string(),
                                    })
                            } else {
                                break;
                            }
                        }
                        Ok(_) => IpcResponse::Error {
                            message: "Invalid IPC auth token".to_string(),
                        },
                        Err(err) => IpcResponse::Error {
                            message: format!("Malformed IPC request: {err}"),
                        },
                    };

                    if let Ok(encoded) = serde_json::to_string(&response) {
                        let _ = stream.write_all(encoded.as_bytes());
                        let _ = stream.write_all(b"\n");
                        let _ = stream.flush();
                    }
                }
            })
            .context("Failed to spawn IPC listener thread")?;

        log::info!("IPC listener bound on 127.0.0.1:{port}");

        Ok(Self { rx, endpoint_path })
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        // Only remove ipc.json if it still belongs to THIS daemon PID so a shutting-down
        // daemon never deletes a newly launched successor daemon's discovery file.
        let owned_by_self = read_running_endpoint()
            .is_none_or(|ep| ep.pid == std::process::id());
        if owned_by_self {
            let _ = std::fs::remove_file(&self.endpoint_path);
        }
    }
}

/// Send a synchronous request from the `--ui` client (or second exe launch) to the running daemon.
pub fn send_request(request: IpcRequest) -> Result<IpcResponse> {
    let path = endpoint_file_path();
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("OurWallpaper daemon is not reachable ({})", path.display()))?;
    let endpoint: IpcEndpoint =
        serde_json::from_str(&raw).context("Corrupted ipc.json endpoint file")?;

    let addr: SocketAddr = format!("127.0.0.1:{}", endpoint.port).parse()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800))
        .context("Failed to connect to OurWallpaper daemon IPC port")?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let env = Envelope {
        token: endpoint.token,
        request,
    };
    let line = serde_json::to_string(&env)?;
    stream.write_all(line.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut reply_line = String::new();
    let limited = (&stream).take(MAX_IPC_LINE_BYTES);
    let mut reader = BufReader::new(limited);
    let bytes = reader.read_line(&mut reply_line)?;
    if bytes == 0 {
        bail!("Daemon closed IPC connection without a response");
    }
    if bytes as u64 >= MAX_IPC_LINE_BYTES && !reply_line.ends_with('\n') {
        bail!("Daemon IPC response exceeded safety size limit");
    }

    let response: IpcResponse =
        serde_json::from_str(&reply_line).context("Failed to decode daemon IPC response")?;
    Ok(response)
}
