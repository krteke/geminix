//! Free-form shell execution. Only the *initial working directory* is checked
//! by SandboxPath; this does not constrain shell commands, paths, filesystem
//! access, network access, or privileges. This is not an OS sandbox.

use std::io;
use std::path::{Component, Path, PathBuf};

use schemars::JsonSchema;
use serde::Deserialize;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::process::{self, ProcessResult};
use crate::sandbox::{SandboxError, SandboxPath, strip_verbatim_prefix};

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub const MAX_TIMEOUT_MS: u64 = 300_000;
pub const MAX_ACCEPTANCE_TIMEOUT_MS: u64 = 600_000;
/// Each stream retains 64 KiB of raw output: 8 KiB head + 56 KiB tail.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Shell {
    #[default]
    Bash,
    Sh,
}

impl Shell {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Sh => "sh",
        }
    }
}

/// Run a nonempty shell command in root or an existing, safe relative subpath.
/// The optional timeout defaults to 60s, is capped at 300s, and rejects zero.
pub async fn execute(
    root: &Path,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    let sandbox = SandboxPath::new(root).map_err(sandbox_error)?;
    execute_with_sandbox(&sandbox, command, subpath, shell, timeout_ms, cancel).await
}

pub async fn execute_with_sandbox(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    let timeout_ms = validate_arguments(command, timeout_ms)?;
    execute_with_sandbox_limit(
        sandbox,
        command,
        subpath,
        shell,
        timeout_ms,
        MAX_TIMEOUT_MS,
        cancel,
    )
    .await
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ShellExecLimits {
    pub(crate) default_timeout_ms: u64,
    pub(crate) max_timeout_ms: u64,
    pub(crate) max_output_bytes: usize,
}

impl Default for ShellExecLimits {
    fn default() -> Self {
        Self {
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            max_timeout_ms: MAX_TIMEOUT_MS,
            max_output_bytes: MAX_OUTPUT_BYTES,
        }
    }
}

pub async fn execute_with_sandbox_limit(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: u64,
    max_timeout_ms: u64,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    execute_configured(
        sandbox,
        command,
        subpath,
        shell,
        Some(timeout_ms),
        ShellExecLimits {
            max_timeout_ms,
            ..ShellExecLimits::default()
        },
        cancel,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_configured(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    limits: ShellExecLimits,
    cancel: CancellationToken,
    cargo_target_dir: Option<&Path>,
) -> io::Result<ProcessResult> {
    let timeout_ms = validate_arguments_with_limits(
        command,
        timeout_ms,
        limits.default_timeout_ms,
        limits.max_timeout_ms,
    )?;
    let cwd = resolve_cwd_with_sandbox(sandbox, subpath)?;
    let mut invocation = build_command(command, shell);
    invocation.current_dir(strip_verbatim_prefix(cwd));
    if let Some(path) = cargo_target_dir {
        invocation.env("CARGO_TARGET_DIR", strip_verbatim_prefix(path));
    }
    process::run(invocation, timeout_ms, limits.max_output_bytes, cancel).await
}

fn validate_arguments(command: &str, timeout_ms: Option<u64>) -> io::Result<u64> {
    validate_arguments_with_limits(command, timeout_ms, DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

fn validate_arguments_with_limits(
    command: &str,
    timeout_ms: Option<u64>,
    default_timeout_ms: u64,
    max_timeout_ms: u64,
) -> io::Result<u64> {
    if command.trim().is_empty() {
        return Err(invalid("command must not be empty"));
    }
    if command.contains('\0') {
        return Err(invalid("command must not contain NUL"));
    }
    let timeout_ms = timeout_ms.unwrap_or(default_timeout_ms);
    if timeout_ms == 0 {
        return Err(invalid("timeout_ms must be positive"));
    }
    Ok(timeout_ms.min(max_timeout_ms))
}

pub(crate) fn resolve_cwd_with_sandbox(
    sandbox: &SandboxPath,
    subpath: Option<&str>,
) -> io::Result<PathBuf> {
    let relative = subpath.unwrap_or(".");
    if sandbox.is_unrestricted() {
        if relative.is_empty() || relative.contains('\0') {
            return Err(invalid("subpath must not be empty or contain NUL"));
        }
    } else {
        validate_relative_subpath(relative)?;
    }
    let cwd = sandbox
        .resolve_existing_in_root(relative)
        .map_err(sandbox_error)?;
    if !cwd.is_dir() {
        return Err(invalid("subpath must name an existing directory"));
    }
    Ok(cwd)
}

fn validate_relative_subpath(subpath: &str) -> io::Result<()> {
    if subpath.is_empty()
        || subpath.contains('\0')
        || subpath.starts_with('/')
        || Path::new(subpath).components().any(|component| {
            matches!(
                component,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
    {
        return Err(invalid(
            "subpath must be a safe relative path without parent traversal",
        ));
    }
    Ok(())
}

fn build_command(command: &str, shell: Shell) -> Command {
    let mut invocation = Command::new(shell.as_str());
    invocation.args(["-c", command]);
    invocation
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn sandbox_error(error: SandboxError) -> io::Error {
    match error {
        SandboxError::Io(error) => error,
        other => io::Error::new(io::ErrorKind::InvalidInput, other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_cwd(root: &Path, subpath: Option<&str>) -> io::Result<PathBuf> {
        let sandbox = SandboxPath::new(root).map_err(sandbox_error)?;
        resolve_cwd_with_sandbox(&sandbox, subpath)
    }

    #[test]
    fn validates_commands_and_timeout_defaults_and_cap() {
        for command in ["", " \r\n\t", "hello\0world"] {
            assert_eq!(
                validate_arguments(command, None).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(validate_arguments("echo hi", None).unwrap(), 60_000);
        assert_eq!(
            validate_arguments("echo hi", Some(u64::MAX)).unwrap(),
            300_000
        );
        assert!(validate_arguments("echo hi", Some(0)).is_err());
        assert_eq!(validate_arguments("echo hi", Some(1)).unwrap(), 1);
    }

    #[test]
    fn rejects_absolute_and_parent_traversal_while_allowing_linux_filenames() {
        for path in ["", "/tmp", "..", "a/../b", "a\0b"] {
            assert!(
                validate_relative_subpath(path).is_err(),
                "accepted {path:?}"
            );
        }
        for path in [
            ".",
            "a",
            "a/b",
            "资料/子目录",
            "a\\b",
            "logs/2026:12:22",
            "a:b",
            "./a",
        ] {
            assert!(validate_relative_subpath(path).is_ok(), "rejected {path:?}");
        }
    }

    #[test]
    fn cwd_requires_existing_in_root_directory() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("资料")).unwrap();
        std::fs::write(root.path().join("file"), "test").unwrap();
        assert_eq!(
            resolve_cwd(root.path(), None).unwrap(),
            std::fs::canonicalize(root.path()).unwrap()
        );
        assert!(
            resolve_cwd(root.path(), Some("资料"))
                .unwrap()
                .ends_with("资料")
        );
        assert!(resolve_cwd(root.path(), Some("missing")).is_err());
        assert!(resolve_cwd(root.path(), Some("file")).is_err());
        assert!(resolve_cwd(root.path(), root.path().to_str()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cwd_rejects_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        assert!(resolve_cwd(root.path(), Some("escape")).is_err());
    }

    #[test]
    fn shell_deserialization_and_schema() {
        assert_eq!(Shell::default(), Shell::Bash);
        assert_eq!(
            serde_json::from_str::<Shell>("\"bash\"").unwrap(),
            Shell::Bash
        );
        assert_eq!(serde_json::from_str::<Shell>("\"sh\"").unwrap(), Shell::Sh);
        for rejected in ["\"powershell\"", "\"cmd\""] {
            assert!(
                serde_json::from_str::<Shell>(rejected).is_err(),
                "{rejected}"
            );
        }
        let schema = serde_json::to_string(&schemars::schema_for!(Shell)).unwrap();
        assert!(schema.contains("bash"));
        assert!(schema.contains("sh"));
    }
}
