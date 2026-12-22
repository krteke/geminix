//! Structured leveled logging built on `tracing` and `tracing-subscriber`.
//!
//! Machine-readable CLI outputs and stdio MCP frames own `stdout`; all tracing
//! output is written exclusively to `stderr` (and, for the long-running gateway,
//! mirrored to a size-bounded, `0600`-permissioned log file under XDG state dir).

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogMode {
    Gateway,
    Cli,
    McpControl,
}

impl LogMode {
    fn default_directive(self) -> &'static str {
        match self {
            Self::Gateway => "geminix=info,warn",
            Self::Cli | Self::McpControl => "geminix=warn",
        }
    }
}

/// Initialize global tracing subscriber (idempotent; safe to call once per process).
///
/// Filter precedence: `GEMINIX_LOG` > `RUST_LOG` > mode default.
/// When `log_file` is provided, logs are mirrored without ANSI colors to that file
/// with automatic rotation at 10 MiB. Returns the opened log file path if active.
pub fn init(mode: LogMode, log_file: Option<&Path>) -> Option<PathBuf> {
    let filter = build_env_filter(mode);
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(io::stderr)
        .with_target(true)
        .compact();

    let (active_log_path, file_layer) = match log_file {
        Some(path) => match RotatingLogWriter::open(path, MAX_LOG_FILE_BYTES) {
            Ok(writer) => (
                Some(path.to_path_buf()),
                Some(
                    tracing_subscriber::fmt::layer()
                        .with_writer(writer)
                        .with_ansi(false)
                        .with_target(true),
                ),
            ),
            Err(err) => {
                eprintln!(
                    "geminix: warning: could not open gateway log file {}: {err}",
                    path.display()
                );
                (None, None)
            }
        },
        None => (None, None),
    };

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer)
        .with(file_layer)
        .try_init();

    active_log_path
}

fn build_env_filter(mode: LogMode) -> EnvFilter {
    let geminix_log = env::var("GEMINIX_LOG").ok();
    let rust_log = env::var("RUST_LOG").ok();
    build_env_filter_from(mode, geminix_log.as_deref(), rust_log.as_deref())
}

fn build_env_filter_from(
    mode: LogMode,
    geminix_log: Option<&str>,
    rust_log: Option<&str>,
) -> EnvFilter {
    for raw in [geminix_log, rust_log].into_iter().flatten() {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && let Ok(parsed) = EnvFilter::try_new(trimmed)
        {
            return parsed;
        }
    }
    EnvFilter::new(mode.default_directive())
}

#[derive(Clone)]
struct RotatingLogWriter {
    inner: Arc<Mutex<RotatingFile>>,
}

struct RotatingFile {
    path: PathBuf,
    file: File,
    written: u64,
    max_bytes: u64,
}

impl RotatingLogWriter {
    fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        if let Ok(meta) = fs::metadata(path)
            && meta.len() >= max_bytes
        {
            let _ = fs::rename(path, rotated_path(path));
        }
        let file = open_private_log(path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            inner: Arc::new(Mutex::new(RotatingFile {
                path: path.to_path_buf(),
                file,
                written,
                max_bytes,
            })),
        })
    }
}

struct LockedLogWriter<'a> {
    inner: &'a Mutex<RotatingFile>,
}

impl<'a> MakeWriter<'a> for RotatingLogWriter {
    type Writer = LockedLogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LockedLogWriter { inner: &self.inner }
    }
}

impl Write for LockedLogWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.written.saturating_add(buf.len() as u64) > guard.max_bytes && guard.written > 0 {
            let _ = guard.file.flush();
            let rotated = rotated_path(&guard.path);
            if fs::rename(&guard.path, &rotated).is_ok()
                && let Ok(fresh) = open_private_log(&guard.path)
            {
                guard.file = fresh;
                guard.written = 0;
            }
        }
        let n = guard.file.write(buf)?;
        guard.written = guard.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.file.flush()
    }
}

fn open_private_log(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn env_filter_prefers_geminix_log_over_rust_log_and_defaults() {
        assert_eq!(
            build_env_filter_from(LogMode::Gateway, Some("geminix=debug"), Some("error"))
                .to_string(),
            "geminix=debug"
        );
        assert_eq!(
            build_env_filter_from(LogMode::Cli, Some("   "), Some("geminix=trace")).to_string(),
            "geminix=trace"
        );
        assert_eq!(
            build_env_filter_from(LogMode::Gateway, None, None).to_string(),
            "geminix=info,warn"
        );
        assert_eq!(
            build_env_filter_from(LogMode::Cli, None, None).to_string(),
            "geminix=warn"
        );
        assert_eq!(
            build_env_filter_from(LogMode::McpControl, Some("invalid[filter"), None).to_string(),
            "geminix=warn"
        );
    }

    #[test]
    fn rotating_log_writer_enforces_0600_and_rotates_on_size_limit() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("logs").join("gateway-3006.log");
        let writer = RotatingLogWriter::open(&path, 32).unwrap();

        {
            let mut handle = writer.make_writer();
            handle.write_all(b"01234567890123456789\n").unwrap();
            handle.flush().unwrap();
        }
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        {
            let mut handle = writer.make_writer();
            handle.write_all(b"second-entry-triggers-rotate\n").unwrap();
            handle.flush().unwrap();
        }

        let rotated = rotated_path(&path);
        assert!(rotated.exists());
        assert_eq!(
            fs::read_to_string(&rotated).unwrap(),
            "01234567890123456789\n"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "second-entry-triggers-rotate\n"
        );
    }
}
