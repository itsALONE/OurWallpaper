use log::{Level, LevelFilter, Log, Metadata, Record};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct LogFileState {
    path: PathBuf,
    file: File,
    bytes_written: u64,
}

struct DualLogger {
    level: LevelFilter,
    file: Option<Mutex<LogFileState>>,
    echo_stderr: bool,
}

fn rotate_log_file_at(log_path: &std::path::Path) -> bool {
    let backup = log_path.with_extension("log.old");
    let temp_old = log_path.with_extension("log.rot");
    // Clean up any leftover temp rotation file from an earlier aborted rotation.
    let _ = std::fs::remove_file(&temp_old);
    if std::fs::rename(log_path, &temp_old).is_err() {
        return false;
    }
    let _ = std::fs::remove_file(&backup);
    if std::fs::rename(&temp_old, &backup).is_err() {
        // Never leave an orphaned `.log.rot` behind: try restoring to `log_path`, else remove.
        if std::fs::rename(&temp_old, log_path).is_err() {
            let _ = std::fs::remove_file(&temp_old);
        }
        return false;
    }
    true
}

impl DualLogger {
    fn write_to_file(&self, bytes: &[u8]) {
        let Some(ref fmutex) = self.file else {
            return;
        };
        let mut st = fmutex.lock().unwrap_or_else(|e| e.into_inner());
        if st.file.write_all(bytes).is_ok() {
            st.bytes_written = st.bytes_written.saturating_add(bytes.len() as u64);
            if st.bytes_written >= MAX_LOG_BYTES {
                let _ = st.file.flush();
                if rotate_log_file_at(&st.path) {
                    if let Ok(fresh) = OpenOptions::new().create(true).append(true).open(&st.path) {
                        st.file = fresh;
                        st.bytes_written = 0;
                    }
                } else {
                    // File is locked by another handle/process; back off to avoid retrying every line.
                    st.bytes_written = MAX_LOG_BYTES / 2;
                }
            }
        }
    }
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
        self.write_to_file(line.as_bytes());
    }

    fn flush(&self) {
        if self.echo_stderr {
            let _ = std::io::stderr().flush();
        }
        if let Some(ref fmutex) = self.file {
            let mut st = fmutex.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.file.flush();
        }
    }
}

static LOGGER_INIT: OnceLock<()> = OnceLock::new();

fn log_file_path_for(file_name: &str) -> PathBuf {
    crate::config::app_data_dir().join(file_name)
}

pub fn init(echo_stderr: bool, debug: bool) {
    init_with_file(echo_stderr, debug, "ourwallpaper.log");
}

pub fn init_with_file(echo_stderr: bool, debug: bool, file_name: &str) {
    LOGGER_INIT.get_or_init(|| {
        let level = if debug || std::env::var("OURWALLPAPER_LOG").ok().as_deref() == Some("debug") {
            LevelFilter::Debug
        } else {
            LevelFilter::Info
        };

        let log_path = log_file_path_for(file_name);
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Prevent unbounded log growth across long-running background daemon sessions (> 2 MB rotates).
        if let Ok(meta) = std::fs::metadata(&log_path)
            && meta.len() >= MAX_LOG_BYTES
        {
            let _ = rotate_log_file_at(&log_path);
        }
        let initial_bytes = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok()
            .map(|f| {
                Mutex::new(LogFileState {
                    path: log_path,
                    file: f,
                    bytes_written: initial_bytes,
                })
            });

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_rotation_succeeds_and_never_leaves_orphaned_rot_file() {
        let dir = std::env::temp_dir().join(format!("ow-log-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("test.log");
        let rot_path = log_path.with_extension("log.rot");
        let old_path = log_path.with_extension("log.old");

        // Normal rotation leaves .log.old and zero .log.rot.
        std::fs::write(&log_path, b"first").unwrap();
        assert!(rotate_log_file_at(&log_path));
        assert!(!log_path.exists());
        assert!(!rot_path.exists());
        assert_eq!(std::fs::read(&old_path).unwrap(), b"first");

        // Blocked backup replacement (directory at .log.old) rolls back without leaving .log.rot.
        std::fs::remove_file(&old_path).unwrap();
        std::fs::create_dir_all(&old_path).unwrap();
        std::fs::write(&log_path, b"second").unwrap();
        assert!(!rotate_log_file_at(&log_path));
        assert!(!rot_path.exists(), "must never leave orphaned .log.rot");
        assert_eq!(std::fs::read(&log_path).unwrap(), b"second");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
