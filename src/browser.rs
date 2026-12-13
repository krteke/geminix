//! Linux Chromium discovery, profile single-instance lock diagnostics, and detached CDP launcher.
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use crate::local_http::get_json;
use crate::paths::AppPaths;

pub const DEFAULT_CDP_PORT: u16 = 9222;
pub const DEFAULT_BROWSER_URL: &str = "https://gemini.google.com/app";
pub const DEFAULT_WAIT_TIMEOUT_SEC: u64 = 15;

const CHROMIUM_PATH_CANDIDATES: &[&str] = &[
    "google-chrome-stable",
    "google-chrome",
    "chromium",
    "chromium-browser",
    "brave-browser",
];

const EXTRA_LINUX_BROWSER_PATHS: &[&str] = &[
    "/var/lib/flatpak/exports/bin/com.google.Chrome",
    "/var/lib/flatpak/exports/bin/org.chromium.Chromium",
    "/snap/bin/chromium",
];

const CDP_POLL_INTERVAL: Duration = Duration::from_millis(200);
const CDP_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_LOG_TAIL_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserOutputFormat {
    Text,
    Json,
}

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("{0}")]
    NotFound(String),
    #[error(
        "Chrome profile '{profile_dir}' is already locked by live PID {pid} while CDP 127.0.0.1:{cdp_port} is unreachable. Launching Chrome on a locked profile silently hands off via SingletonSocket and ignores --remote-debugging-port={cdp_port}. Close PID {pid} first or pass a different --profile-dir."
    )]
    ProfileLocked {
        pid: u32,
        profile_dir: String,
        cdp_port: u16,
    },
    #[error(
        "No graphical display detected (neither DISPLAY nor WAYLAND_DISPLAY is set). Start geminix browser from a desktop session with X11 or Wayland."
    )]
    NoDisplay,
    #[error(
        "Browser exited early before CDP became reachable (exit_code={exit_code:?}, log={log_path}){tail_suffix}"
    )]
    EarlyExit {
        exit_code: Option<i32>,
        log_path: String,
        tail_suffix: String,
    },
    #[error(
        "Timed out after {timeout_sec}s waiting for Chrome CDP on 127.0.0.1:{cdp_port} (log={log_path}){tail_suffix}"
    )]
    CdpTimeout {
        cdp_port: u16,
        timeout_sec: u64,
        log_path: String,
        tail_suffix: String,
    },
    #[error("browser launch error: {0}")]
    Io(String),
}

impl BrowserError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "browser_not_found",
            Self::ProfileLocked { .. } => "profile_locked",
            Self::NoDisplay => "no_display",
            Self::EarlyExit { .. } => "early_exit",
            Self::CdpTimeout { .. } => "cdp_timeout",
            Self::Io(_) => "io_error",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProfileLockStatus {
    Unlocked,
    Live {
        pid: u32,
        hostname: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cmdline: Option<String>,
        socket_active: bool,
    },
    Stale {
        pid: u32,
        hostname: String,
        reason: String,
    },
    OtherHost {
        pid: u32,
        hostname: String,
        local_hostname: String,
    },
    Malformed {
        raw: String,
    },
}

impl ProfileLockStatus {
    pub fn live_pid(&self) -> Option<u32> {
        match self {
            Self::Live { pid, .. } => Some(*pid),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BrowserStartResult {
    pub ok: bool,
    pub status: String,
    pub already_running: bool,
    pub cdp_port: u16,
    pub cdp_url: String,
    pub profile_dir: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct BrowserStartOptions {
    pub cdp_port: u16,
    pub profile_dir: Option<PathBuf>,
    pub browser: Option<PathBuf>,
    pub url: String,
    pub wait_timeout_sec: u64,
    pub format: BrowserOutputFormat,
    pub require_display: bool,
    pub log_path: Option<PathBuf>,
}

impl Default for BrowserStartOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserStartOptions {
    pub fn new() -> Self {
        Self {
            cdp_port: DEFAULT_CDP_PORT,
            profile_dir: None,
            browser: None,
            url: DEFAULT_BROWSER_URL.to_owned(),
            wait_timeout_sec: DEFAULT_WAIT_TIMEOUT_SEC,
            format: BrowserOutputFormat::Text,
            require_display: true,
            log_path: None,
        }
    }

    pub fn with_cdp_port(mut self, cdp_port: u16) -> Self {
        self.cdp_port = cdp_port;
        self
    }

    pub fn with_profile_dir(mut self, profile_dir: Option<PathBuf>) -> Self {
        self.profile_dir = profile_dir;
        self
    }

    pub fn with_browser(mut self, browser: Option<PathBuf>) -> Self {
        self.browser = browser;
        self
    }

    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    pub fn with_wait_timeout_sec(mut self, wait_timeout_sec: u64) -> Self {
        self.wait_timeout_sec = wait_timeout_sec;
        self
    }

    pub fn with_format(mut self, format: BrowserOutputFormat) -> Self {
        self.format = format;
        self
    }

    pub fn with_require_display(mut self, require_display: bool) -> Self {
        self.require_display = require_display;
        self
    }

    pub fn with_log_path(mut self, log_path: Option<PathBuf>) -> Self {
        self.log_path = log_path;
        self
    }

    pub fn resolve_profile_dir(&self) -> Result<PathBuf, BrowserError> {
        if let Some(dir) = &self.profile_dir {
            return Ok(dir.clone());
        }
        AppPaths::resolve()
            .map(|paths| paths.chrome_profile_dir())
            .map_err(|err| BrowserError::Io(format!("failed to resolve XDG cache dir: {err}")))
    }

    pub fn resolve_log_path(&self) -> Result<PathBuf, BrowserError> {
        if let Some(path) = &self.log_path {
            return Ok(path.clone());
        }
        AppPaths::resolve()
            .map(|paths| paths.runtime_dir.join("browser-launch.log"))
            .map_err(|err| BrowserError::Io(format!("failed to resolve XDG runtime dir: {err}")))
    }

    pub fn check_display(&self) -> Result<(), BrowserError> {
        if !self.require_display {
            return Ok(());
        }
        if has_gui_display() {
            Ok(())
        } else {
            Err(BrowserError::NoDisplay)
        }
    }

    pub async fn start(&self) -> Result<BrowserStartResult, BrowserError> {
        let cdp_url = format!("http://127.0.0.1:{}", self.cdp_port);

        if let Some(browser_version) = probe_cdp_version(self.cdp_port, CDP_PROBE_TIMEOUT).await {
            let profile_dir = self
                .resolve_profile_dir()
                .unwrap_or_else(|_| PathBuf::from("$XDG_CACHE_HOME/geminix/chrome-profile"));
            return Ok(BrowserStartResult {
                ok: true,
                status: "already_running".to_owned(),
                already_running: true,
                cdp_port: self.cdp_port,
                cdp_url,
                profile_dir,
                browser: None,
                pid: None,
                url: self.url.clone(),
                browser_version,
                log_path: None,
            });
        }

        let profile_dir = self.resolve_profile_dir()?;
        if let ProfileLockStatus::Live { pid, .. } = inspect_profile_lock(&profile_dir) {
            return Err(BrowserError::ProfileLocked {
                pid,
                profile_dir: profile_dir.display().to_string(),
                cdp_port: self.cdp_port,
            });
        }

        self.check_display()?;

        let browser_bin = discover_chromium_browser(self.browser.as_deref())?;
        fs::create_dir_all(&profile_dir).map_err(|err| {
            BrowserError::Io(format!(
                "failed to create Chrome profile dir '{}': {err}",
                profile_dir.display()
            ))
        })?;

        let log_path = self.resolve_log_path()?;
        if let Some(parent) = log_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|err| {
                BrowserError::Io(format!(
                    "failed to create runtime log dir '{}': {err}",
                    parent.display()
                ))
            })?;
        }
        let stderr_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
            .map_err(|err| {
                BrowserError::Io(format!(
                    "failed to open browser launch log '{}': {err}",
                    log_path.display()
                ))
            })?;

        let mut cmd = Command::new(&browser_bin);
        cmd.arg(format!("--remote-debugging-port={}", self.cdp_port))
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg(&self.url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|err| {
            BrowserError::Io(format!(
                "failed to spawn '{}': {err}",
                browser_bin.display()
            ))
        })?;
        let pid = child.id();

        let timeout_sec = self.wait_timeout_sec.max(1);
        let deadline = Instant::now() + Duration::from_secs(timeout_sec);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let tail = read_log_tail(&log_path, MAX_LOG_TAIL_BYTES);
                    return Err(BrowserError::EarlyExit {
                        exit_code: status.code(),
                        log_path: log_path.display().to_string(),
                        tail_suffix: format_tail_suffix(&tail),
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    return Err(BrowserError::Io(format!(
                        "failed to check browser process status: {err}"
                    )));
                }
            }

            if let Some(browser_version) = probe_cdp_version(self.cdp_port, CDP_PROBE_TIMEOUT).await
            {
                return Ok(BrowserStartResult {
                    ok: true,
                    status: "started".to_owned(),
                    already_running: false,
                    cdp_port: self.cdp_port,
                    cdp_url,
                    profile_dir,
                    browser: Some(browser_bin),
                    pid: Some(pid),
                    url: self.url.clone(),
                    browser_version,
                    log_path: Some(log_path),
                });
            }

            if Instant::now() >= deadline {
                if let Ok(Some(status)) = child.try_wait() {
                    let tail = read_log_tail(&log_path, MAX_LOG_TAIL_BYTES);
                    return Err(BrowserError::EarlyExit {
                        exit_code: status.code(),
                        log_path: log_path.display().to_string(),
                        tail_suffix: format_tail_suffix(&tail),
                    });
                }
                let tail = read_log_tail(&log_path, MAX_LOG_TAIL_BYTES);
                return Err(BrowserError::CdpTimeout {
                    cdp_port: self.cdp_port,
                    timeout_sec,
                    log_path: log_path.display().to_string(),
                    tail_suffix: format_tail_suffix(&tail),
                });
            }

            tokio::time::sleep(CDP_POLL_INTERVAL).await;
        }
    }
}

pub fn discover_chromium_browser(explicit: Option<&Path>) -> Result<PathBuf, BrowserError> {
    let env_override = env::var_os("GEMINIX_BROWSER");
    let path_env = env::var_os("PATH");
    let extra: Vec<PathBuf> = EXTRA_LINUX_BROWSER_PATHS
        .iter()
        .map(PathBuf::from)
        .collect();
    discover_chromium_browser_with(
        explicit,
        env_override.as_deref(),
        path_env.as_deref(),
        &extra,
    )
}

pub fn discover_chromium_browser_with(
    explicit: Option<&Path>,
    env_override: Option<&OsStr>,
    path_env: Option<&OsStr>,
    extra_candidates: &[PathBuf],
) -> Result<PathBuf, BrowserError> {
    let explicit_override = explicit
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| ("--browser", path.to_path_buf()))
        .or_else(|| {
            env_override
                .filter(|val| !val.is_empty())
                .map(|val| ("GEMINIX_BROWSER", PathBuf::from(val)))
        });

    if let Some((source, candidate)) = explicit_override {
        if let Some(resolved) = resolve_executable_candidate(&candidate, path_env) {
            return Ok(resolved);
        }
        return Err(BrowserError::NotFound(format!(
            "Configured browser from {source} ('{}') was not found or is not an executable file.",
            candidate.display()
        )));
    }

    if let Some(paths) = path_env {
        for binary in CHROMIUM_PATH_CANDIDATES {
            for dir in env::split_paths(paths) {
                let candidate = dir.join(binary);
                if is_executable_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }

    for candidate in extra_candidates {
        if is_executable_file(candidate) {
            return Ok(candidate.clone());
        }
    }

    Err(BrowserError::NotFound(format!(
        "No Chromium-based browser found in PATH ({}) or standard Flatpak/Snap locations ({}). Install Chrome/Chromium or pass --browser / GEMINIX_BROWSER.",
        CHROMIUM_PATH_CANDIDATES.join(", "),
        EXTRA_LINUX_BROWSER_PATHS.join(", ")
    )))
}

fn resolve_executable_candidate(candidate: &Path, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let raw = candidate.to_string_lossy();
    if candidate.is_absolute() || raw.contains('/') {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }
    let paths = path_env?;
    for dir in env::split_paths(paths) {
        let full = dir.join(candidate);
        if is_executable_file(&full) {
            return Some(full);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn local_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let name = String::from_utf8_lossy(&buf[..end]).trim().to_owned();
            if !name.is_empty() {
                return name;
            }
        }
    }
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

pub fn inspect_profile_lock(profile_dir: &Path) -> ProfileLockStatus {
    let host = local_hostname();
    inspect_profile_lock_with(profile_dir, Path::new("/proc"), &host)
}

pub fn inspect_profile_lock_with(
    profile_dir: &Path,
    proc_root: &Path,
    local_host: &str,
) -> ProfileLockStatus {
    let lock_path = profile_dir.join("SingletonLock");
    let meta = match fs::symlink_metadata(&lock_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return ProfileLockStatus::Unlocked,
        Err(err) => {
            return ProfileLockStatus::Malformed {
                raw: err.to_string(),
            };
        }
    };
    if !meta.file_type().is_symlink() {
        return ProfileLockStatus::Malformed {
            raw: "SingletonLock is not a symlink".to_owned(),
        };
    }
    let target = match fs::read_link(&lock_path) {
        Ok(target) => target,
        Err(err) => {
            return ProfileLockStatus::Malformed {
                raw: err.to_string(),
            };
        }
    };
    let raw = target.to_string_lossy().into_owned();
    let Some((hostname, pid_str)) = raw.rsplit_once('-') else {
        return ProfileLockStatus::Malformed { raw };
    };
    if hostname.is_empty() {
        return ProfileLockStatus::Malformed { raw };
    }
    let Ok(pid) = pid_str.parse::<u32>() else {
        return ProfileLockStatus::Malformed { raw };
    };
    if pid == 0 {
        return ProfileLockStatus::Malformed { raw };
    }

    if hostname != local_host {
        return ProfileLockStatus::OtherHost {
            pid,
            hostname: hostname.to_owned(),
            local_hostname: local_host.to_owned(),
        };
    }

    let proc_dir = proc_root.join(pid.to_string());
    let Ok(stat) = fs::read_to_string(proc_dir.join("stat")) else {
        return ProfileLockStatus::Stale {
            pid,
            hostname: hostname.to_owned(),
            reason: format!("PID {pid} is not running"),
        };
    };
    let Some(state) = parse_proc_stat_state(&stat) else {
        return ProfileLockStatus::Stale {
            pid,
            hostname: hostname.to_owned(),
            reason: format!("unable to parse /proc/{pid}/stat"),
        };
    };
    if matches!(state, 'Z' | 'X' | 'x') {
        return ProfileLockStatus::Stale {
            pid,
            hostname: hostname.to_owned(),
            reason: format!("PID {pid} is in terminated/zombie state '{state}'"),
        };
    }

    let cmdline_bytes = fs::read(proc_dir.join("cmdline")).unwrap_or_default();
    let cmdline = decode_proc_cmdline(&cmdline_bytes);
    let socket_active = is_singleton_socket_active(&profile_dir.join("SingletonSocket"));
    if cmdline_is_chromium_browser(&cmdline) || socket_active {
        ProfileLockStatus::Live {
            pid,
            hostname: hostname.to_owned(),
            cmdline: (!cmdline.is_empty()).then_some(cmdline),
            socket_active,
        }
    } else {
        ProfileLockStatus::Stale {
            pid,
            hostname: hostname.to_owned(),
            reason: format!("PID {pid} cmdline does not reference Chrome, Chromium, or Brave"),
        }
    }
}

fn parse_proc_stat_state(stat: &str) -> Option<char> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.trim_start().chars().next()
}

fn decode_proc_cmdline(raw: &[u8]) -> String {
    raw.split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn cmdline_is_chromium_browser(cmdline: &str) -> bool {
    let lower = cmdline.to_ascii_lowercase();
    lower.contains("chrome") || lower.contains("chromium") || lower.contains("brave")
}

#[cfg(unix)]
fn is_singleton_socket_active(socket_path: &Path) -> bool {
    UnixStream::connect(socket_path).is_ok()
}

#[cfg(not(unix))]
fn is_singleton_socket_active(_socket_path: &Path) -> bool {
    false
}

fn has_gui_display() -> bool {
    has_gui_display_with(
        env::var_os("DISPLAY").as_deref(),
        env::var_os("WAYLAND_DISPLAY").as_deref(),
    )
}

fn has_gui_display_with(display: Option<&OsStr>, wayland_display: Option<&OsStr>) -> bool {
    display.is_some_and(|v| !v.is_empty()) || wayland_display.is_some_and(|v| !v.is_empty())
}

async fn probe_cdp_version(cdp_port: u16, timeout: Duration) -> Option<Option<String>> {
    let val: Value = get_json(cdp_port, "/json/version", timeout).await.ok()?;
    let obj = val.as_object()?;
    if !obj.contains_key("Browser") && !obj.contains_key("webSocketDebuggerUrl") {
        return None;
    }
    let version = obj
        .get("Browser")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(version)
}

fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let len = meta.len();
    if len > max_bytes as u64 {
        let _ = file.seek(SeekFrom::Start(len - max_bytes as u64));
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).trim().to_owned()
}

fn format_tail_suffix(tail: &str) -> String {
    if tail.is_empty() {
        String::new()
    } else {
        format!("\n--- browser stderr tail ---\n{tail}")
    }
}

pub fn format_browser_start_result(
    result: &BrowserStartResult,
    format: BrowserOutputFormat,
) -> String {
    match format {
        BrowserOutputFormat::Json => serde_json::to_string_pretty(result).unwrap_or_default(),
        BrowserOutputFormat::Text => {
            let mut lines = Vec::new();
            if result.already_running {
                let ver = result.browser_version.as_deref().unwrap_or("unknown");
                lines.push(format!(
                    "[OK] browser already_running on {} (version={ver})",
                    result.cdp_url
                ));
            } else {
                let ver = result.browser_version.as_deref().unwrap_or("unknown");
                lines.push(format!(
                    "[OK] browser started on {} (pid={}, version={ver})",
                    result.cdp_url,
                    result
                        .pid
                        .map_or_else(|| "unknown".to_owned(), |p| p.to_string())
                ));
            }
            if let Some(browser) = &result.browser {
                lines.push(format!("  browser: {}", browser.display()));
            }
            lines.push(format!("  profile_dir: {}", result.profile_dir.display()));
            lines.push(format!("  url: {}", result.url));
            if let Some(log_path) = &result.log_path {
                lines.push(format!("  log: {}", log_path.display()));
            }
            lines.join("\n")
        }
    }
}

pub fn format_browser_start_error(
    error: &BrowserError,
    cdp_port: u16,
    format: BrowserOutputFormat,
) -> String {
    match format {
        BrowserOutputFormat::Json => serde_json::to_string_pretty(&serde_json::json!({
            "ok": false,
            "error_kind": error.kind(),
            "cdp_port": cdp_port,
            "error": error.to_string(),
        }))
        .unwrap_or_default(),
        BrowserOutputFormat::Text => format!("[FAIL] geminix browser start: {error}"),
    }
}

pub async fn run_browser_start(opts: BrowserStartOptions) -> i32 {
    let format = opts.format;
    let cdp_port = opts.cdp_port;
    match opts.start().await {
        Ok(result) => {
            println!("{}", format_browser_start_result(&result, format));
            0
        }
        Err(error) => {
            match format {
                BrowserOutputFormat::Json => {
                    println!("{}", format_browser_start_error(&error, cdp_port, format));
                }
                BrowserOutputFormat::Text => {
                    eprintln!("{}", format_browser_start_error(&error, cdp_port, format));
                }
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::tempdir;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn write_exec(path: &Path) {
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn write_non_exec(path: &Path) {
        fs::write(path, "not executable").unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn browser_discovery_honors_override_path_priority_and_flatpak_fallback() {
        let dir = tempdir().unwrap();
        let bin1 = dir.path().join("bin1");
        let bin2 = dir.path().join("bin2");
        let extra_dir = dir.path().join("extra");
        fs::create_dir_all(&bin1).unwrap();
        fs::create_dir_all(&bin2).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();

        let custom = dir.path().join("custom-chrome");
        write_exec(&custom);
        let env_browser = dir.path().join("env-chrome");
        write_exec(&env_browser);

        let chromium = bin1.join("chromium");
        let chrome_stable = bin2.join("google-chrome-stable");
        let non_exec_stable = bin1.join("google-chrome-stable");
        write_exec(&chromium);
        write_exec(&chrome_stable);
        write_non_exec(&non_exec_stable);

        let path_env = env::join_paths([&bin1, &bin2]).unwrap();
        let flatpak_chrome = extra_dir.join("com.google.Chrome");
        write_exec(&flatpak_chrome);

        // 1. Explicit --browser beats GEMINIX_BROWSER and PATH.
        let found = discover_chromium_browser_with(
            Some(&custom),
            Some(env_browser.as_os_str()),
            Some(&path_env),
            std::slice::from_ref(&flatpak_chrome),
        )
        .unwrap();
        assert_eq!(found, custom);

        // 2. GEMINIX_BROWSER beats PATH.
        let found = discover_chromium_browser_with(
            None,
            Some(env_browser.as_os_str()),
            Some(&path_env),
            std::slice::from_ref(&flatpak_chrome),
        )
        .unwrap();
        assert_eq!(found, env_browser);

        // 3. PATH priority prefers google-chrome-stable over chromium and skips non-executable files.
        let found = discover_chromium_browser_with(
            None,
            None,
            Some(&path_env),
            std::slice::from_ref(&flatpak_chrome),
        )
        .unwrap();
        assert_eq!(found, chrome_stable);

        // 4. Falls back to Flatpak/Snap extra paths when PATH has no match.
        let empty_path = OsString::from(dir.path().join("empty").as_os_str());
        let found = discover_chromium_browser_with(
            None,
            None,
            Some(&empty_path),
            std::slice::from_ref(&flatpak_chrome),
        )
        .unwrap();
        assert_eq!(found, flatpak_chrome);

        // 5. Invalid explicit override fails closed instead of falling back.
        let missing = dir.path().join("does-not-exist");
        let err = discover_chromium_browser_with(
            Some(&missing),
            None,
            Some(&path_env),
            std::slice::from_ref(&flatpak_chrome),
        )
        .unwrap_err();
        assert_eq!(err.kind(), "browser_not_found");
    }

    #[cfg(unix)]
    #[test]
    fn singleton_lock_parses_live_stale_other_host_and_hyphenated_hostnames() {
        let dir = tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        fs::create_dir_all(&proc_root).unwrap();

        // 1. Unlocked when SingletonLock does not exist.
        let unlocked_profile = dir.path().join("unlocked");
        fs::create_dir_all(&unlocked_profile).unwrap();
        assert_eq!(
            inspect_profile_lock_with(&unlocked_profile, &proc_root, "dev-box-1"),
            ProfileLockStatus::Unlocked
        );

        // 2. Live same-host dangling symlink with hyphenated hostname.
        let live_profile = dir.path().join("live");
        fs::create_dir_all(&live_profile).unwrap();
        symlink("dev-box-1-4242", live_profile.join("SingletonLock")).unwrap();
        let pid_dir = proc_root.join("4242");
        fs::create_dir_all(&pid_dir).unwrap();
        fs::write(pid_dir.join("stat"), "4242 (chrome) S 1 4242 4242 0 -1\n").unwrap();
        fs::write(
            pid_dir.join("cmdline"),
            b"/opt/google/chrome/chrome\0--user-data-dir=/tmp/p\0",
        )
        .unwrap();
        assert_eq!(
            inspect_profile_lock_with(&live_profile, &proc_root, "dev-box-1"),
            ProfileLockStatus::Live {
                pid: 4242,
                hostname: "dev-box-1".to_owned(),
                cmdline: Some("/opt/google/chrome/chrome --user-data-dir=/tmp/p".to_owned()),
                socket_active: false,
            }
        );

        // 3. Stale dead PID (no /proc/<pid>/stat).
        let stale_dead = dir.path().join("stale-dead");
        fs::create_dir_all(&stale_dead).unwrap();
        symlink("dev-box-1-99999", stale_dead.join("SingletonLock")).unwrap();
        assert!(matches!(
            inspect_profile_lock_with(&stale_dead, &proc_root, "dev-box-1"),
            ProfileLockStatus::Stale { pid: 99999, .. }
        ));

        // 4. Stale zombie process.
        let stale_zombie = dir.path().join("stale-zombie");
        fs::create_dir_all(&stale_zombie).unwrap();
        symlink("dev-box-1-5050", stale_zombie.join("SingletonLock")).unwrap();
        let z_dir = proc_root.join("5050");
        fs::create_dir_all(&z_dir).unwrap();
        fs::write(z_dir.join("stat"), "5050 (chrome (main)) Z 1 5050\n").unwrap();
        fs::write(z_dir.join("cmdline"), b"google-chrome\0").unwrap();
        assert!(matches!(
            inspect_profile_lock_with(&stale_zombie, &proc_root, "dev-box-1"),
            ProfileLockStatus::Stale { pid: 5050, .. }
        ));

        // 5. Stale PID reused by unrelated process.
        let stale_other_proc = dir.path().join("stale-reused");
        fs::create_dir_all(&stale_other_proc).unwrap();
        symlink("dev-box-1-6060", stale_other_proc.join("SingletonLock")).unwrap();
        let o_dir = proc_root.join("6060");
        fs::create_dir_all(&o_dir).unwrap();
        fs::write(o_dir.join("stat"), "6060 (bash) S 1 6060\n").unwrap();
        fs::write(o_dir.join("cmdline"), b"/bin/bash\0").unwrap();
        assert!(matches!(
            inspect_profile_lock_with(&stale_other_proc, &proc_root, "dev-box-1"),
            ProfileLockStatus::Stale { pid: 6060, .. }
        ));

        // 6. Other host.
        let other_host = dir.path().join("other-host");
        fs::create_dir_all(&other_host).unwrap();
        symlink("remote-host-7777", other_host.join("SingletonLock")).unwrap();
        assert_eq!(
            inspect_profile_lock_with(&other_host, &proc_root, "dev-box-1"),
            ProfileLockStatus::OtherHost {
                pid: 7777,
                hostname: "remote-host".to_owned(),
                local_hostname: "dev-box-1".to_owned(),
            }
        );
    }

    #[test]
    fn formats_text_and_json_outputs_for_success_and_error() {
        let res = BrowserStartResult {
            ok: true,
            status: "started".to_owned(),
            already_running: false,
            cdp_port: 9222,
            cdp_url: "http://127.0.0.1:9222".to_owned(),
            profile_dir: PathBuf::from("/tmp/chrome-profile"),
            browser: Some(PathBuf::from("/usr/bin/google-chrome-stable")),
            pid: Some(12345),
            url: DEFAULT_BROWSER_URL.to_owned(),
            browser_version: Some("Chrome/136.0.0.0".to_owned()),
            log_path: Some(PathBuf::from("/run/user/1000/geminix/browser-launch.log")),
        };

        let text = format_browser_start_result(&res, BrowserOutputFormat::Text);
        assert!(text.contains("[OK] browser started on http://127.0.0.1:9222"));
        assert!(text.contains("pid=12345"));
        assert!(text.contains("profile_dir: /tmp/chrome-profile"));

        let json_str = format_browser_start_result(&res, BrowserOutputFormat::Json);
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["status"], "started");
        assert_eq!(parsed["already_running"], false);
        assert_eq!(parsed["cdp_port"], 9222);
        assert_eq!(parsed["pid"], 12345);

        let err = BrowserError::ProfileLocked {
            pid: 4321,
            profile_dir: "/tmp/chrome-profile".to_owned(),
            cdp_port: 9222,
        };
        let err_text = format_browser_start_error(&err, 9222, BrowserOutputFormat::Text);
        assert!(err_text.contains("PID 4321"));
        assert!(err_text.contains("SingletonSocket"));
        let err_json: Value = serde_json::from_str(&format_browser_start_error(
            &err,
            9222,
            BrowserOutputFormat::Json,
        ))
        .unwrap();
        assert_eq!(err_json["ok"], false);
        assert_eq!(err_json["error_kind"], "profile_locked");
        assert_eq!(err_json["cdp_port"], 9222);

        assert!(!has_gui_display_with(None, None));
        assert!(has_gui_display_with(Some(OsStr::new(":0")), None));
        assert!(has_gui_display_with(None, Some(OsStr::new("wayland-0"))));
    }

    #[tokio::test]
    async fn browser_start_succeeds_idempotently_when_cdp_is_already_reachable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"Browser":"Chrome/136.0.0.0","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/browser/test"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let dir = tempdir().unwrap();
        let opts = BrowserStartOptions::new()
            .with_cdp_port(port)
            .with_profile_dir(Some(dir.path().to_path_buf()))
            .with_require_display(false);
        let res = opts.start().await.unwrap();
        assert!(res.already_running);
        assert_eq!(res.status, "already_running");
        assert_eq!(res.cdp_port, port);
        assert_eq!(res.browser_version.as_deref(), Some("Chrome/136.0.0.0"));
        let _ = server.await;
    }
}
