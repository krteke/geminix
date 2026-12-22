//! Supervised process execution, not an OS/filesystem sandbox.
//!
//! Both streams are drained concurrently and continuously, including after the
//! immediate process exits. The deadline covers waiting *and* pipe EOF. Dropping
//! this future (including task abort) kills the supervised tree via an RAII guard.
//! Unix uses a new process group (a deliberately daemonizing program can escape it).
//!
//! `max_bytes` is a **per-stream raw-byte** retention budget. `HeadTail` keeps
//! up to 8 KiB at the front and the remaining budget at the back (64 KiB means
//! 8 KiB + 56 KiB); an omission marker is extra. `Prefix` keeps only the first
//! `max_bytes`, without a marker, for machine-consumed output such as git diff.
//! UTF-8 cut points move inward; malformed bytes elsewhere are decoded lossily.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const HEAD_BYTES: usize = 8 * 1024;
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureMode {
    #[default]
    HeadTail,
    Prefix,
}

#[derive(Debug, Serialize)]
pub struct ProcessResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// Raw bytes actually read, before UTF-8 decoding or truncation. On forced
    /// termination these do not include bytes a child never managed to write.
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_omitted_bytes: u64,
    pub stderr_omitted_bytes: u64,
}

/// Run with a per-stream head/tail capture budget. Stdin is closed; stdout and
/// stderr are always captured. No shell is implicitly added by this function.
pub async fn run(
    command: Command,
    timeout_ms: u64,
    max_bytes: usize,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    run_with_capture(
        command,
        timeout_ms,
        max_bytes,
        CaptureMode::HeadTail,
        cancel,
    )
    .await
}

/// Like `run`, with an explicit output retention policy. A zero timeout or
/// capture budget is rejected. Unlike shell::execute, this generic runner does
/// not impose the shell-specific 300-second timeout cap.
pub async fn run_with_capture(
    mut command: Command,
    timeout_ms: u64,
    max_bytes: usize,
    capture_mode: CaptureMode,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    if timeout_ms == 0 || max_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "timeout_ms and max_bytes must be positive",
        ));
    }
    let started = Instant::now();
    let deadline = started
        .checked_add(Duration::from_millis(timeout_ms))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "timeout_ms is too large"))?;
    let mut stdout = Capture::new(max_bytes, capture_mode);
    let mut stderr = Capture::new(max_bytes, capture_mode);
    if cancel.is_cancelled() {
        return Ok(make_result(None, stdout, stderr, started, false, true));
    }

    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // There is intentionally no await between spawn and acquiring the guard.
    let (mut child, mut tree) = platform::spawn(&mut command)?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout pipe"))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing stderr pipe"))?;
    let mut status = None;

    enum Completion {
        Finished(io::Result<()>),
        Timeout,
        Cancelled,
    }
    let completion = {
        let execution = async {
            tokio::try_join!(
                wait(&mut child, &mut status),
                drain(&mut stdout_pipe, &mut stdout),
                drain(&mut stderr_pipe, &mut stderr),
            )?;
            Ok(())
        };
        tokio::pin!(execution);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Completion::Cancelled,
            _ = tokio::time::sleep_until(deadline) => Completion::Timeout,
            result = &mut execution => Completion::Finished(result),
        }
    };

    // Also kill descendants after normal completion, even if they closed their
    // inherited pipes and outlived their parent; the process group is killed here.
    // Drop does the same if any earlier operation errors or the future is dropped.
    // Cleanup is best effort so a kill failure cannot discard the child's result.
    let _ = tree.terminate();
    let (timed_out, cancelled) = match completion {
        Completion::Finished(result) => {
            result?;
            (false, false)
        }
        reason => {
            // Killing the tree is synchronous; reaping and final pipe draining
            // are bounded separately, never an unbounded wait after the deadline.
            let _ = child.start_kill();
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, async {
                tokio::try_join!(
                    wait(&mut child, &mut status),
                    drain(&mut stdout_pipe, &mut stdout),
                    drain(&mut stderr_pipe, &mut stderr),
                )
            })
            .await;
            (
                matches!(reason, Completion::Timeout),
                matches!(reason, Completion::Cancelled),
            )
        }
    };
    Ok(make_result(
        status, stdout, stderr, started, timed_out, cancelled,
    ))
}

async fn wait(child: &mut Child, status: &mut Option<ExitStatus>) -> io::Result<()> {
    *status = Some(child.wait().await?);
    Ok(())
}

async fn drain(reader: &mut (impl AsyncRead + Unpin), capture: &mut Capture) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        capture.push(&buffer[..count]);
    }
}

fn make_result(
    status: Option<ExitStatus>,
    stdout: Capture,
    stderr: Capture,
    started: Instant,
    timed_out: bool,
    cancelled: bool,
) -> ProcessResult {
    let stdout_total_bytes = stdout.total;
    let stderr_total_bytes = stderr.total;
    let (stdout, stdout_omitted_bytes) = stdout.finish();
    let (stderr, stderr_omitted_bytes) = stderr.finish();
    ProcessResult {
        exit_code: status.and_then(|status| status.code()),
        stdout,
        stderr,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        timed_out,
        cancelled,
        truncated: stdout_omitted_bytes != 0 || stderr_omitted_bytes != 0,
        stdout_truncated: stdout_omitted_bytes != 0,
        stderr_truncated: stderr_omitted_bytes != 0,
        stdout_total_bytes,
        stderr_total_bytes,
        stdout_omitted_bytes,
        stderr_omitted_bytes,
    }
}

pub(crate) struct Capture {
    mode: CaptureMode,
    head_limit: usize,
    tail_limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl Capture {
    pub(crate) fn new(max_bytes: usize, mode: CaptureMode) -> Self {
        match mode {
            CaptureMode::HeadTail => {
                let head_limit = HEAD_BYTES.min(max_bytes);
                Self::with_head_tail(head_limit, max_bytes - head_limit)
            }
            CaptureMode::Prefix => Self {
                mode,
                head_limit: max_bytes,
                tail_limit: 0,
                head: Vec::new(),
                tail: VecDeque::new(),
                total: 0,
            },
        }
    }

    pub(crate) fn with_head_tail(head_limit: usize, tail_limit: usize) -> Self {
        Self {
            mode: CaptureMode::HeadTail,
            head_limit,
            tail_limit,
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let count = (self.head_limit - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..count]);
        let bytes = &bytes[count..];
        if self.tail_limit == 0 {
            return;
        }
        if bytes.len() >= self.tail_limit {
            self.tail.clear();
            self.tail.extend(&bytes[bytes.len() - self.tail_limit..]);
        } else {
            let discard = (self.tail.len() + bytes.len()).saturating_sub(self.tail_limit);
            self.tail.drain(..discard);
            self.tail.extend(bytes);
        }
    }

    pub(crate) fn finish(mut self) -> (String, u64) {
        let retained = self.head.len() + self.tail.len();
        if self.total <= retained as u64 {
            // Do not decode a complete character split between the head/tail
            // buffers separately when no truncation actually happened.
            self.head.extend(self.tail);
            return (String::from_utf8_lossy(&self.head).into_owned(), 0);
        }
        let head = &self.head[..utf8_prefix_end(&self.head)];
        let tail = self.tail.make_contiguous();
        let tail_start = tail
            .iter()
            .take_while(|byte| (**byte & 0xc0) == 0x80)
            .count();
        let tail = &tail[tail_start..];
        let omitted = self.total.saturating_sub((head.len() + tail.len()) as u64);
        let mut text = String::from_utf8_lossy(head).into_owned();
        if self.mode == CaptureMode::HeadTail {
            text.push_str(&format!("\n[... {omitted} bytes omitted ...]\n"));
            text.push_str(&String::from_utf8_lossy(tail));
        }
        (text, omitted)
    }
}

/// Strip only an incomplete final UTF-8 sequence, not malformed bytes inside
/// the retained output (those are handled by from_utf8_lossy).
fn utf8_prefix_end(bytes: &[u8]) -> usize {
    let Some(mut start) = bytes.len().checked_sub(1) else {
        return 0;
    };
    while start > 0 && (bytes[start] & 0xc0) == 0x80 {
        start -= 1;
    }
    let width = match bytes[start] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if bytes.len() - start < width {
        start
    } else {
        bytes.len()
    }
}

/// Parse the single-character process state (field 3) from `/proc/<pid>/stat`.
#[must_use]
pub fn parse_proc_stat_state(stat: &str) -> Option<char> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.trim_start().chars().next()
}

/// Parse the process start time in clock ticks since boot (field 22) from `/proc/<pid>/stat`.
#[must_use]
pub fn parse_proc_stat_starttime(stat: &str) -> Option<u64> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Decode a NUL-separated `/proc/<pid>/cmdline` buffer into a display string.
#[must_use]
pub fn decode_proc_cmdline(raw: &[u8]) -> String {
    raw.split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Read the start time (field 22) of `pid` from an injectable `proc_root`.
#[must_use]
pub fn read_proc_starttime_in(proc_root: &Path, pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let stat = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    parse_proc_stat_starttime(&stat)
}

/// Read the start time (field 22) of `pid` from `/proc/<pid>/stat`.
#[must_use]
pub fn read_proc_starttime(pid: u32) -> Option<u64> {
    read_proc_starttime_in(Path::new("/proc"), pid)
}

/// Check whether a `/proc/<pid>/stat` line represents a live (non-zombie/dead)
/// process, optionally verifying its start time to guard against PID reuse.
#[must_use]
pub fn proc_stat_indicates_alive(stat: &str, expected_starttime: Option<u64>) -> bool {
    let Some(state) = parse_proc_stat_state(stat) else {
        return false;
    };
    if matches!(state, 'Z' | 'X' | 'x') {
        return false;
    }
    match expected_starttime {
        Some(expected) => parse_proc_stat_starttime(stat) == Some(expected),
        None => true,
    }
}

/// Pure `/proc`-based liveness probe against an injectable `proc_root` (ideal for tests).
#[must_use]
pub fn process_alive_in(proc_root: &Path, pid: u32, expected_starttime: Option<u64>) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(stat) = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) else {
        return false;
    };
    proc_stat_indicates_alive(&stat, expected_starttime)
}

/// Check whether a process owned by the current user is still alive (not dead,
/// not zombie, and not another user's process returning `EPERM`).
#[must_use]
pub fn process_alive(pid: u32) -> bool {
    process_alive_with_starttime(pid, None)
}

/// Check whether `pid` is alive and signalable by the current user, excluding
/// zombie/dead states and optionally verifying `/proc/<pid>/stat` start time to
/// prevent PID-reuse false positives.
#[must_use]
pub fn process_alive_with_starttime(pid: u32, expected_starttime: Option<u64>) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(rpid) = rustix::process::Pid::from_raw(raw) else {
        return false;
    };
    // Only treat `Ok(())` as alive: `ESRCH` means gone, and `EPERM` means the PID
    // belongs to another user (not our own instance).
    if rustix::process::test_kill_process(rpid).is_err() {
        return false;
    }
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => proc_stat_indicates_alive(&stat, expected_starttime),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(_) => expected_starttime.is_none(),
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, kill_process_group};

    pub(super) struct TreeGuard {
        pub(super) process_group: Option<Pid>,
    }

    impl TreeGuard {
        pub(super) fn terminate(&mut self) -> io::Result<()> {
            if let Some(group) = self.process_group.take()
                && let Err(errno) = kill_process_group(group, Signal::KILL)
                && !is_ignorable_kill_errno(errno)
            {
                return Err(io::Error::from_raw_os_error(errno.raw_os_error()));
            }
            Ok(())
        }
    }

    impl Drop for TreeGuard {
        fn drop(&mut self) {
            let _ = self.terminate();
        }
    }

    pub(super) fn is_ignorable_kill_errno(errno: Errno) -> bool {
        matches!(errno, Errno::SRCH | Errno::PERM)
    }

    pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, TreeGuard)> {
        command.process_group(0);
        let child = command.spawn()?;
        let id = child
            .id()
            .ok_or_else(|| io::Error::other("missing process id"))?;
        let raw = i32::try_from(id).map_err(|_| io::Error::other("process id does not fit i32"))?;
        let process_group = Pid::from_raw(raw)
            .ok_or_else(|| io::Error::other("process id must be strictly positive"))?;
        Ok((
            child,
            TreeGuard {
                process_group: Some(process_group),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::Errno;

    #[test]
    fn kill_errno_classification() {
        assert!(platform::is_ignorable_kill_errno(Errno::SRCH));
        assert!(platform::is_ignorable_kill_errno(Errno::PERM));
        assert!(!platform::is_ignorable_kill_errno(Errno::INVAL));
        assert!(!platform::is_ignorable_kill_errno(Errno::IO));
    }

    #[tokio::test]
    async fn terminate_clears_process_group() {
        let mut command = Command::new("sleep");
        command.arg("30").kill_on_drop(true);
        let (mut child, mut tree) = platform::spawn(&mut command).unwrap();
        assert!(tree.process_group.is_some());

        tree.terminate().unwrap();
        assert_eq!(tree.process_group, None);
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("process group did not terminate")
            .unwrap();
    }

    #[test]
    fn head_tail_keeps_chinese_utf8_boundaries_and_exact_omission_count() {
        let input = "中文边界🙂".repeat(10_000);
        let mut capture = Capture::new(64 * 1024, CaptureMode::HeadTail);
        for chunk in input.as_bytes().chunks(997) {
            capture.push(chunk);
            assert!(capture.head.len() + capture.tail.len() <= 64 * 1024);
        }
        assert_eq!(capture.total, input.len() as u64);
        let (text, omitted) = capture.finish();
        let (head, rest) = text.split_once("\n[... ").unwrap();
        let (marker, tail) = rest.split_once(" ...]\n").unwrap();
        assert!(input.starts_with(head));
        assert!(input.ends_with(tail));
        assert!(!text.contains('\u{fffd}'));
        assert!(head.len() <= 8192 && tail.len() <= 56 * 1024);
        assert_eq!(omitted, (input.len() - head.len() - tail.len()) as u64);
        assert_eq!(marker, format!("{omitted} bytes omitted"));
    }

    #[test]
    fn prefix_does_not_add_marker_or_split_chinese() {
        let mut capture = Capture::new(8, CaptureMode::Prefix);
        capture.push("中文你好".as_bytes());
        let (text, omitted) = capture.finish();
        assert_eq!(text, "中文");
        assert_eq!(omitted, 6);
    }

    #[test]
    fn untruncated_output_decodes_across_head_tail_and_read_boundaries() {
        let input = format!("{}中文🙂", "a".repeat(8191));
        let mut capture = Capture::new(65536, CaptureMode::HeadTail);
        for byte in input.as_bytes() {
            capture.push(&[*byte]);
        }
        assert_eq!(capture.finish(), (input, 0));
    }

    #[test]
    fn tail_handles_a_single_large_read_and_prefix_stays_bounded() {
        let mut capture = Capture::new(8195, CaptureMode::HeadTail);
        capture.push(&vec![b'a'; 100_000]);
        capture.push(b"xyz");
        assert_eq!(capture.head.len() + capture.tail.len(), 8195);
        let (text, omitted) = capture.finish();
        assert!(text.ends_with("xyz"));
        assert_eq!(omitted, 100_003 - 8195);
        let mut prefix = Capture::new(2, CaptureMode::Prefix);
        prefix.push(b"abcdef");
        assert_eq!(prefix.finish(), ("ab".into(), 4));
    }

    #[tokio::test]
    async fn rejects_zero_limits_before_spawning() {
        for (timeout, bytes) in [(0, 1), (1, 0)] {
            let error = run(
                Command::new("nonexistent-program"),
                timeout,
                bytes,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[tokio::test]
    async fn pre_cancel_does_not_spawn() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = run(Command::new("nonexistent-program"), 1000, 1, cancel)
            .await
            .unwrap();
        assert!(result.cancelled && !result.timed_out);
        assert_eq!(result.exit_code, None);
        assert!(result.stdout.is_empty());
    }

    #[test]
    fn proc_stat_parsing_and_liveness_handle_zombies_and_pid_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let make_stat = |pid: u32, comm: &str, state: char, starttime: u64| {
            format!(
                "{pid} ({comm}) {state} 1 {pid} {pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 {starttime} 0 0"
            )
        };

        let live_dir = dir.path().join("42");
        fs::create_dir(&live_dir).unwrap();
        fs::write(
            live_dir.join("stat"),
            make_stat(42, "my (weird) proc", 'S', 987654),
        )
        .unwrap();

        let zombie_dir = dir.path().join("43");
        fs::create_dir(&zombie_dir).unwrap();
        fs::write(zombie_dir.join("stat"), make_stat(43, "defunct", 'Z', 111)).unwrap();

        let dead_dir = dir.path().join("44");
        fs::create_dir(&dead_dir).unwrap();
        fs::write(dead_dir.join("stat"), make_stat(44, "dead", 'X', 222)).unwrap();

        assert_eq!(read_proc_starttime_in(dir.path(), 42), Some(987654));
        assert!(process_alive_in(dir.path(), 42, None));
        assert!(process_alive_in(dir.path(), 42, Some(987654)));
        assert!(
            !process_alive_in(dir.path(), 42, Some(123456)),
            "mismatched starttime must detect PID reuse"
        );
        assert!(!process_alive_in(dir.path(), 43, None));
        assert!(!process_alive_in(dir.path(), 44, None));
        assert!(!process_alive_in(dir.path(), 99, None));
        assert!(!process_alive_in(dir.path(), 0, None));
    }

    #[test]
    fn process_alive_recognizes_self_and_rejects_pid_zero_and_wrong_starttime() {
        let self_pid = std::process::id();
        let start = read_proc_starttime(self_pid).expect("self /proc stat starttime");
        assert!(process_alive(self_pid));
        assert!(process_alive_with_starttime(self_pid, Some(start)));
        assert!(!process_alive_with_starttime(
            self_pid,
            Some(start.wrapping_add(1))
        ));
        assert!(!process_alive(0));
    }
}
