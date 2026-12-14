use log::{Level, LevelFilter, Log, Metadata, Record};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

struct DualLogger {
    level: LevelFilter,
    file: Option<Mutex<File>>,
    echo_stderr: bool,
}

impl Log for DualLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let h = (secs / 3600) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        let level_tag = match record.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        let line = format!(
            "[{:02}:{:02}:{:02}] [{}] [{}] {}\n",
            h,
            m,
            s,
            level_tag,
            record.target(),
            record.args()
        );

        if self.echo_stderr {
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
        if let Some(ref fmutex) = self.file
            && let Ok(mut f) = fmutex.lock()
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {
        if self.echo_stderr {
            let _ = std::io::stderr().flush();
        }
        if let Some(ref fmutex) = self.file
            && let Ok(mut f) = fmutex.lock()
        {
            let _ = f.flush();
        }
    }
}

static LOGGER_INIT: OnceLock<()> = OnceLock::new();

pub fn log_file_path() -> PathBuf {
    crate::config::app_data_dir().join("ourwallpaper.log")
}

pub fn init(echo_stderr: bool, debug: bool) {
    LOGGER_INIT.get_or_init(|| {
        let level = if debug || std::env::var("OURWALLPAPER_LOG").ok().as_deref() == Some("debug") {
            LevelFilter::Debug
        } else {
            LevelFilter::Info
        };

        let log_path = log_file_path();
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Prevent unbounded log growth across long-running background daemon sessions (> 2 MB rotates).
        const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
        if let Ok(meta) = std::fs::metadata(&log_path)
            && meta.len() >= MAX_LOG_BYTES
        {
            let backup = log_path.with_extension("log.old");
            let _ = std::fs::remove_file(&backup);
            let _ = std::fs::rename(&log_path, &backup);
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok()
            .map(Mutex::new);

        let logger = Box::new(DualLogger {
            level,
            file,
            echo_stderr,
        });

        if log::set_boxed_logger(logger).is_ok() {
            log::set_max_level(level);
        }
    });
}
