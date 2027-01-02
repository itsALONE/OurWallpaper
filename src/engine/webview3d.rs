use crate::config::app_data_dir;
use crate::platform::win32_desktop::{DesktopHost, WallpaperWindow, create_wallpaper_window};
use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND,
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
};
use webview2_com::ProcessFailedEventHandler;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows};

const MAX_HTTP_REQ_LINE_BYTES: u64 = 8192;
const MAX_CONCURRENT_HTTP_WORKERS: usize = 16;

const WEBVIEW_INIT_SCRIPT: &str = r#"
(function() {
  if (window.__ourwallpaperHooked) return;
  window.__ourwallpaperHooked = true;

  var paused = false;
  var queuedRafs = new Map();
  var fakeRafId = -1;
  var nativeRaf = window.requestAnimationFrame.bind(window);
  var nativeCancelRaf = window.cancelAnimationFrame.bind(window);

  window.requestAnimationFrame = function(cb) {
    if (paused) {
      if (queuedRafs.size >= 128) {
        var firstKey = queuedRafs.keys().next().value;
        queuedRafs.delete(firstKey);
      }
      var id = fakeRafId--;
      queuedRafs.set(id, cb);
      return id;
    }
    return nativeRaf(cb);
  };

  window.cancelAnimationFrame = function(id) {
    if (queuedRafs.has(id)) {
      queuedRafs.delete(id);
      return;
    }
    return nativeCancelRaf(id);
  };

  window.__ourwallpaperSetPaused = function(p) {
    var next = !!p;
    if (paused === next) return;
    paused = next;
    try {
      document.querySelectorAll('video').forEach(function(v) {
        v.muted = true;
        if (paused) v.pause(); else v.play().catch(function(){});
      });
    } catch (_) {}
    if (!paused && queuedRafs.size > 0) {
      var batch = Array.from(queuedRafs.values());
      queuedRafs.clear();
      for (var i = 0; i < batch.length; i++) {
        nativeRaf(batch[i]);
      }
    }
  };

  window.__ourwallpaperSetBrightness = function(b) {
    var n = Number(b);
    var v = Number.isFinite(n) ? Math.max(0.0, Math.min(1.0, n)) : 1.0;
    try {
      if (document.documentElement) {
        document.documentElement.style.filter = v < 0.999 ? ('brightness(' + v.toFixed(3) + ')') : '';
      }
    } catch (_) {}
  };

  window.__ourwallpaperMouse = function(px, py, nx, ny) {
    var dpr = (window.devicePixelRatio && window.devicePixelRatio > 0) ? window.devicePixelRatio : 1;
    var cx = (window.innerWidth > 0 && Number.isFinite(nx)) ? (nx * window.innerWidth) : (px / dpr);
    var cy = (window.innerHeight > 0 && Number.isFinite(ny)) ? (ny * window.innerHeight) : (py / dpr);
    window.__ourwallpaperCursor = { x: cx, y: cy, px: px, py: py, nx: nx, ny: ny };
    try {
      var init = {
        bubbles: true,
        cancelable: false,
        clientX: cx,
        clientY: cy,
        screenX: cx,
        screenY: cy,
        pointerType: 'mouse'
      };
      var canvas = document.querySelector('canvas');
      var target = canvas || document.body || document.documentElement;
      if (target) {
        if (typeof PointerEvent !== 'undefined') {
          target.dispatchEvent(new PointerEvent('pointermove', init));
        }
        target.dispatchEvent(new MouseEvent('mousemove', init));
      } else {
        window.dispatchEvent(new MouseEvent('mousemove', init));
      }
    } catch (_) {}
  };

  function applyWallpaperStyles() {
    try {
      if (document.documentElement) {
        document.documentElement.style.overflow = 'hidden';
        document.documentElement.style.margin = '0';
        document.documentElement.style.padding = '0';
        document.documentElement.style.background = '#080b11';
      }
      if (document.body) {
        document.body.style.overflow = 'hidden';
        document.body.style.margin = '0';
        document.body.style.padding = '0';
        document.body.style.userSelect = 'none';
      }
      document.querySelectorAll('audio, video').forEach(function(m) {
        m.muted = true;
      });
    } catch (_) {}
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', applyWallpaperStyles);
  } else {
    applyWallpaperStyles();
  }
})();
"#;

// Every successful CoInitializeEx, including S_FALSE, owns one thread-local reference.
struct StaGuard(std::marker::PhantomData<std::rc::Rc<()>>);

impl StaGuard {
    fn acquire() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .context("WebView2 needs a single-threaded COM apartment")?;
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for StaGuard {
    fn drop(&mut self) {
        // The guard cannot move to another thread and outlives the WebView and WebContext.
        unsafe { CoUninitialize() };
    }
}

fn percent_encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            other => {
                out.push_str(&format!("%{other:02X}"));
            }
        }
    }
    out
}

fn scene_navigation(entry: &str, target: &str) -> bool {
    target.split('#').next() == Some(entry)
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(s) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(s, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mime_type_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("glb") => "model/gltf-binary",
        Some("gltf") => "model/gltf+json",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("glsl" | "vert" | "frag" | "wgsl" | "txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Lightweight loopback HTTP/1.1 static asset server for local HTML5 / Three.js / WebGL wallpapers.
/// Eliminates `file://` CORS blocks on ES modules, textures, GLSL shaders, and `.glb` assets.
pub struct LocalWebAssetServer {
    port: u16,
    entry_file: String,
    stop: Arc<AtomicBool>,
    active_workers: Arc<AtomicUsize>,
    worker: Option<JoinHandle<()>>,
}

impl LocalWebAssetServer {
    pub fn start(html_path: &Path) -> Result<Self> {
        if !html_path.is_file() {
            bail!("Web wallpaper entry file not found: {}", html_path.display());
        }
        let root_dir = html_path
            .parent()
            .context("Web wallpaper entry path has no parent directory")?
            .canonicalize()
            .with_context(|| format!("Failed to resolve directory for {}", html_path.display()))?;
        let entry_file = html_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("index.html")
            .to_string();

        let listener =
            TcpListener::bind("127.0.0.1:0").context("Failed to bind local WebGL asset server")?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let active_workers = Arc::new(AtomicUsize::new(0));
        let active_workers_bg = Arc::clone(&active_workers);

        let worker = std::thread::Builder::new()
            .name("ourwallpaper-web-assets".to_string())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            let root_clone = root_dir.clone();
                            let prev = active_workers_bg.fetch_add(1, Ordering::AcqRel);
                            if prev < MAX_CONCURRENT_HTTP_WORKERS {
                                let workers_ref = Arc::clone(&active_workers_bg);
                                let spawned = std::thread::Builder::new()
                                    .name("ourwallpaper-web-req".to_string())
                                    .spawn(move || {
                                        serve_http_connection(stream, &root_clone);
                                        workers_ref.fetch_sub(1, Ordering::AcqRel);
                                    });
                                if spawned.is_err() {
                                    active_workers_bg.fetch_sub(1, Ordering::AcqRel);
                                }
                            } else {
                                active_workers_bg.fetch_sub(1, Ordering::AcqRel);
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                                let _ = stream.write_all(
                                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                        }
                        Err(_) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            })
            .context("Failed to spawn WebGL asset server thread")?;

        Ok(Self {
            port,
            entry_file,
            stop,
            active_workers,
            worker: Some(worker),
        })
    }

    pub fn entry_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/{}",
            self.port,
            percent_encode_path_segment(&self.entry_file)
        )
    }
}

impl Drop for LocalWebAssetServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(50),
        );
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        // Wait briefly for any in-flight request workers to release open file handles cleanly.
        let deadline = Instant::now() + Duration::from_millis(400);
        while self.active_workers.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn serve_http_connection(mut stream: TcpStream, canonical_root: &Path) {
    // On Windows Winsock, accepted sockets inherit the listener's non-blocking flag (`FIONBIO`).
    // Switch explicitly back to blocking mode so `read_line` obeys our read/write timeouts instead
    // of spuriously failing with `WouldBlock` and sending TCP RST (10053) to WebView2.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut request_line = String::new();
    {
        let limited = (&stream).take(MAX_HTTP_REQ_LINE_BYTES * 2);
        let mut reader = BufReader::new(limited);
        if reader.read_line(&mut request_line).is_err()
            || request_line.len() as u64 >= MAX_HTTP_REQ_LINE_BYTES
        {
            return;
        }
        // Drain remaining HTTP request headers up to the blank CRLF separator so Winsock
        // never sends a TCP RST (WSAECONNABORTED 10053) on unread receive-buffer bytes at close.
        let mut hdr = String::new();
        for _ in 0..64 {
            hdr.clear();
            match reader.read_line(&mut hdr) {
                Ok(0) | Err(_) => break,
                Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                Ok(_) => {}
            }
        }
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    if method != "GET" && method != "HEAD" {
        let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }

    let path_only = raw_target.split('?').next().unwrap_or("/");
    let decoded = percent_decode(path_only);
    let rel = decoded.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };

    // Reject path traversal, NUL bytes, Windows drive-letter prefixes, and absolute paths cleanly.
    if rel.contains('\0')
        || rel.contains(':')
        || Path::new(rel).is_absolute()
        || rel.split(['/', '\\']).any(|seg| seg == "..")
    {
        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }

    let candidate = canonical_root.join(rel);
    let Ok(resolved) = candidate.canonicalize() else {
        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    if !crate::engine::local_files::inside(canonical_root, &candidate) || !resolved.is_file() {
        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }

    let Ok(mut file) = std::fs::File::open(&resolved) else {
        let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mime = mime_type_for_path(&resolved);
    // Same-origin loopback server: omit wildcard CORS so external websites cannot probe local assets.
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {file_len}\r\nCache-Control: no-cache\r\nContent-Security-Policy: base-uri 'self'; object-src 'none'; frame-src 'none'; frame-ancestors 'none'; form-action 'none'; default-src 'self' https: data: blob: 'unsafe-inline' 'unsafe-eval'\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(header.as_bytes()).is_ok() && method == "GET" {
        let _ = std::io::copy(&mut file, &mut stream);
    }
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

/// Returns `true` for WebView2 `ProcessFailed` kinds that leave a WebGL wallpaper blank,
/// frozen, or detached and therefore require recreating the WebView2 host.
pub(crate) fn is_fatal_webview_process_failure(kind: i32) -> bool {
    matches!(
        COREWEBVIEW2_PROCESS_FAILED_KIND(kind),
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
            | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
            | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
            | COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED
            | COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED
    )
}

/// Borderless Windows 11 Edge WebView2 host attached strictly behind `SHELLDLL_DefView`
/// for interactive WebGL / Three.js / Steam Workshop `Type: Web` 3D wallpapers.
pub struct WebViewWallpaperHost {
    _html_path: String,
    // Keep WebView dropped BEFORE `window` and `_web_context` so HWND stays alive during COM teardown.
    webview: Option<WebView>,
    process_failed: Arc<AtomicBool>,
    process_failed_token: Option<i64>,
    window: WallpaperWindow,
    _web_context: WebContext,
    _asset_server: LocalWebAssetServer,
    paused: bool,
    surface_hidden: bool,
    last_bounds: std::cell::Cell<(u32, u32)>,
    last_mouse_push: Option<Instant>,
    last_cursor: Option<(i32, i32)>,
    last_brightness: f32,
    _sta: StaGuard,
}

impl WebViewWallpaperHost {
    pub fn new(
        host: &DesktopHost,
        monitor_name: &str,
        screen_x: i32,
        screen_y: i32,
        width: u32,
        height: u32,
        html_path: &str,
    ) -> Result<Self> {
        let sta = StaGuard::acquire()?;

        let asset_server = LocalWebAssetServer::start(Path::new(html_path))?;
        let url = asset_server.entry_url();

        let window = create_wallpaper_window(
            host,
            format!("{monitor_name}_Web3D"),
            screen_x,
            screen_y,
            width,
            height,
        )?;

        let data_dir = app_data_dir().join("webview2_cache");
        let _ = std::fs::create_dir_all(&data_dir);
        let mut web_context = WebContext::new(Some(data_dir));

        let bounds = Rect {
            position: PhysicalPosition::new(0i32, 0i32).into(),
            size: PhysicalSize::new(width.max(1), height.max(1)).into(),
        };

        let entry = url.clone();
        let webview = WebViewBuilder::new_with_web_context(&mut web_context)
            .with_navigation_handler(move |target| scene_navigation(&entry, &target))
            .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
            .with_download_started_handler(|_, _| false)
            .with_url(&url)
            .with_bounds(bounds)
            .with_background_color((8, 11, 17, 255))
            .with_autoplay(true)
            .with_initialization_script(WEBVIEW_INIT_SCRIPT)
            .with_additional_browser_args(
                "--mute-audio --disable-backgrounding-occluded-windows --autoplay-policy=no-user-gesture-required",
            )
            .build_as_child(&window)
            .map_err(|err| {
                log::warn!("WebView2 initialization error: {err}");
                anyhow::anyhow!(
                    "Interactive 3D web engine could not start. Please install Microsoft Edge WebView2 Runtime."
                )
            })?;

        let process_failed = Arc::new(AtomicBool::new(false));
        let process_failed_flag = Arc::clone(&process_failed);
        let mon_label = monitor_name.to_string();
        let mut process_failed_token = None;
        let handler = ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
            let (fatal, kind_val) = match args {
                Some(ref a) => {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    if unsafe { a.ProcessFailedKind(&mut kind) }.is_ok() {
                        (is_fatal_webview_process_failure(kind.0), kind.0)
                    } else {
                        (true, -1)
                    }
                }
                None => (true, -1),
            };
            if fatal {
                log::warn!(
                    "WebView2 3D process failed on '{}' (kind={kind_val}); marking surface for recovery",
                    mon_label
                );
                process_failed_flag.store(true, Ordering::Release);
            } else {
                log::debug!(
                    "Non-fatal WebView2 helper process event on '{}' (kind={kind_val})",
                    mon_label
                );
            }
            Ok(())
        }));
        let mut token: i64 = 0;
        match unsafe { webview.webview().add_ProcessFailed(&handler, &mut token) } {
            Ok(()) => process_failed_token = Some(token),
            Err(err) => {
                log::debug!("Could not register WebView2 ProcessFailed handler on '{monitor_name}': {err}");
            }
        }

        log::info!(
            "Attached WebView2 3D WebGL wallpaper '{}' on '{}' ({}x{}) via {}",
            html_path,
            monitor_name,
            width,
            height,
            url
        );

        Ok(Self {
            _html_path: html_path.to_string(),
            webview: Some(webview),
            process_failed,
            process_failed_token,
            window,
            _web_context: web_context,
            _asset_server: asset_server,
            paused: false,
            surface_hidden: false,
            last_bounds: std::cell::Cell::new((width.max(1), height.max(1))),
            last_mouse_push: None,
            last_cursor: None,
            last_brightness: 1.0,
            _sta: sta,
        })
    }

    pub fn has_process_failed(&self) -> bool {
        self.process_failed.load(Ordering::Acquire)
    }

    /// Pause or resume WebGL animation.
    /// When `hide_surface == false` (Manual Pause or Battery Pause where the desktop stays visible),
    /// halts WebGL animation (`0% GPU`) while keeping the frozen frame cleanly visible on screen
    /// so the native static Windows wallpaper never flashes through.
    /// Only hides the child HWND/WebView2 when `hide_surface == true` (100% fullscreen occlusion).
    pub fn set_paused(&mut self, paused: bool, hide_surface: bool) {
        let want_hidden = paused && hide_surface;
        if self.paused == paused && self.surface_hidden == want_hidden {
            return;
        }
        let pause_changed = self.paused != paused;
        let hide_changed = self.surface_hidden != want_hidden;
        self.paused = paused;
        self.surface_hidden = want_hidden;

        if let Some(ref wv) = self.webview {
            if pause_changed {
                let js = if paused {
                    "if(window.__ourwallpaperSetPaused)window.__ourwallpaperSetPaused(true);"
                } else {
                    "if(window.__ourwallpaperSetPaused)window.__ourwallpaperSetPaused(false);"
                };
                let _ = wv.evaluate_script(js);
            }
            if hide_changed {
                let _ = wv.set_visible(!want_hidden);
            }
        }
        if hide_changed {
            self.window.set_visible(!want_hidden);
        }
    }

    pub fn ensure_visible_behind_icons(&self, host: &DesktopHost) -> bool {
        if self.has_process_failed() {
            return false;
        }
        if self.surface_hidden {
            // Even while hidden under a fullscreen game, verify window/Explorer/Progman/parent are still alive.
            return self.window.is_alive()
                && unsafe {
                    IsWindow(Some(host.parent_hwnd)).as_bool()
                        && IsWindow(Some(host.progman_hwnd)).as_bool()
                };
        }
        let ok = self.window.ensure_visible_behind_icons(host);
        if ok && let Some(ref wv) = self.webview {
            let (cw, ch) = self.window.current_client_size();
            let sz = (cw.max(1), ch.max(1));
            if self.last_bounds.get() != sz {
                self.last_bounds.set(sz);
                let _ = wv.set_bounds(Rect {
                    position: PhysicalPosition::new(0i32, 0i32).into(),
                    size: PhysicalSize::new(sz.0, sz.1).into(),
                });
            }
        }
        ok
    }

    /// Forward live desktop cursor coordinates & live Brightness/OLED Dim into the WebView2 3D page.
    pub fn update_live_state(
        &mut self,
        global_cursor: Option<(i32, i32)>,
        brightness: f32,
        oled_mul: f32,
        paused: bool,
        hide_surface: bool,
    ) {
        let clamped_b = (brightness.clamp(0.30, 1.0) * oled_mul.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        if let Some(ref wv) = self.webview
            && (clamped_b - self.last_brightness).abs() >= 0.01
        {
            self.last_brightness = clamped_b;
            let _ = wv.evaluate_script(&format!(
                "if(window.__ourwallpaperSetBrightness)window.__ourwallpaperSetBrightness({clamped_b:.3});"
            ));
        }

        self.set_paused(paused, hide_surface);
        if paused {
            return;
        }
        let Some(ref wv) = self.webview else {
            return;
        };

        if let Some((cx, cy)) = global_cursor
            && self
                .last_mouse_push
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(33))
        {
            let lx = (cx - self.window.screen_x).clamp(0, self.window.width as i32);
            let ly = (cy - self.window.screen_y).clamp(0, self.window.height as i32);
            let moved = self
                .last_cursor
                .is_none_or(|(px, py)| (px - lx).abs() >= 2 || (py - ly).abs() >= 2);
            if moved {
                self.last_cursor = Some((lx, ly));
                self.last_mouse_push = Some(Instant::now());
                let w = self.window.width.max(1) as f32;
                let h = self.window.height.max(1) as f32;
                let nx = (lx as f32 / w).clamp(0.0, 1.0);
                let ny = (ly as f32 / h).clamp(0.0, 1.0);
                let _ = wv.evaluate_script(&format!(
                    "if(window.__ourwallpaperMouse)window.__ourwallpaperMouse({lx},{ly},{nx:.4},{ny:.4});"
                ));
            }
        }
    }
}

impl Drop for WebViewWallpaperHost {
    fn drop(&mut self) {
        if let Some(wv) = self.webview.take() {
            if let Some(token) = self.process_failed_token.take() {
                let _ = unsafe { wv.webview().remove_ProcessFailed(token) };
            }
            let _ = wv.evaluate_script(
                "if(window.__ourwallpaperSetPaused)window.__ourwallpaperSetPaused(true);",
            );
            let _ = wv.set_visible(false);
            drop(wv);
        }
        self.window.set_visible(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_web_hosts_release_sta_and_respect_existing_mta() {
        std::thread::spawn(|| {
            use windows::Win32::System::Com::COINIT_MULTITHREADED;
            let first = StaGuard::acquire().unwrap();
            let second = StaGuard::acquire().unwrap();
            drop(first);
            assert!(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err());
            drop(second);
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().unwrap();
            assert!(StaGuard::acquire().is_err());
            unsafe { CoUninitialize() };
        })
        .join()
        .unwrap();
    }

    #[test]
    fn local_web_asset_server_serves_html_and_blocks_traversal() {
        let dir = std::env::temp_dir().join(format!("ourwallpaper_web_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let html = dir.join("index.html");
        std::fs::write(&html, "<!doctype html><canvas id='c'></canvas>").unwrap();

        let server = LocalWebAssetServer::start(&html).expect("start local asset server");
        let url = server.entry_url();
        assert!(url.starts_with("http://127.0.0.1:"));

        let mut resp = ureq::get(&url).call().expect("GET index.html");
        let body = resp.body_mut().read_to_string().unwrap();
        assert!(body.contains("<canvas id='c'>"));

        // Verify path traversal & Windows drive-letter attempts are rejected cleanly
        let bad_url = format!("http://127.0.0.1:{}/../Windows/win.ini", server.port);
        assert!(ureq::get(&bad_url).call().is_err());
        let bad_drive = format!("http://127.0.0.1:{}/C:/Windows/win.ini", server.port);
        assert!(ureq::get(&bad_drive).call().is_err());

        // Verify spaces & `#` in entry filename are properly percent-encoded and served
        let fancy_html = dir.join("My 3D Scene #1.html");
        std::fs::write(&fancy_html, "<!doctype html><div>ok</div>").unwrap();
        let server2 = LocalWebAssetServer::start(&fancy_html).expect("start server with fancy name");
        let url2 = server2.entry_url();
        assert!(url2.contains("%231.html"));
        let mut resp2 = ureq::get(&url2).call().expect("GET encoded html");
        assert!(resp2.body_mut().read_to_string().unwrap().contains("<div>ok</div>"));
        drop(server2);

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn scene_navigation_only_allows_entry_and_fragments() {
    let entry = "http://127.0.0.1:1234/index.html";
    assert!(scene_navigation(entry, &format!("{entry}#view")));
    for target in ["https://example.com", "file:///view", "mailto:test@example.com",
        "http://127.0.0.1:1235/index.html", "http://127.0.0.1:1234/index.html.other"] {
        assert!(!scene_navigation(entry, target));
    }
}

#[test]
fn webview_mouse_init_script_converts_physical_pixels_to_css_viewport_coords() {
    assert!(
        WEBVIEW_INIT_SCRIPT.contains("window.devicePixelRatio"),
        "init script must fall back to devicePixelRatio"
    );
    assert!(
        WEBVIEW_INIT_SCRIPT.contains("nx * window.innerWidth")
            && WEBVIEW_INIT_SCRIPT.contains("ny * window.innerHeight"),
        "init script must compute exact CSS viewport coordinates from normalized coordinates"
    );
    assert!(
        WEBVIEW_INIT_SCRIPT.contains("clientX: cx") && WEBVIEW_INIT_SCRIPT.contains("clientY: cy"),
        "MouseEvent/PointerEvent must receive CSS clientX/clientY rather than raw physical px/py"
    );
    assert!(
        !WEBVIEW_INIT_SCRIPT.contains("clientX: px") && !WEBVIEW_INIT_SCRIPT.contains("clientY: py"),
        "Raw physical coordinates must not be dispatched as CSS clientX/clientY"
    );
}

#[test]
fn webview_process_failure_classification_marks_fatal_render_and_gpu_crashes() {
    assert!(is_fatal_webview_process_failure(
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED.0
    ));
    assert!(is_fatal_webview_process_failure(
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED.0
    ));
    assert!(is_fatal_webview_process_failure(
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE.0
    ));
    assert!(is_fatal_webview_process_failure(
        COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED.0
    ));
    assert!(is_fatal_webview_process_failure(
        COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED.0
    ));
    // Non-fatal helper/utility exits should not force full wallpaper teardowns.
    assert!(!is_fatal_webview_process_failure(4));
    assert!(!is_fatal_webview_process_failure(5));
}
