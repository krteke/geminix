use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::git_diff::git;
use crate::process::{CaptureMode, run_with_capture};
use crate::read_output::sha256_hex;
use crate::redact::Redactor;
use crate::runtime_state::{
    Isolation, IsolationResult, Lease, ManagedTaskRequest, RuntimeState, make_directory,
    write_atomic,
};
use crate::sandbox::strip_verbatim_prefix;

const MAX_PATCH_BYTES: usize = 8 * 1024 * 1024;
const WORKTREE_OPTIONS: &[&str] = &["--", ".", ":(exclude,glob)**/.mcp-trash/**"];

pub async fn prepare(root: &Path, id: &str, request: &ManagedTaskRequest) -> io::Result<Lease> {
    crate::runtime_state::validate_task_id(id)?;
    let original_root = fs::canonicalize(root)?;
    let mut lease = Lease {
        task_id: id.to_owned(),
        original_root: original_root.clone(),
        active_root: original_root.clone(),
        worker_pid: request.worker_pid,
        expires_at: Utc::now()
            + TimeDelta::seconds(request.timeout_sec.clamp(1, 86_400) as i64 + 15),
        isolation: None,
    };
    if !request.isolate {
        return Ok(lease);
    }
    let repo = checked(
        git(&original_root).args(["rev-parse", "--show-toplevel"]),
        "resolve Git repository",
        8 * 1024,
    )
    .await?;
    let repo_root = fs::canonicalize(repo.trim_end())?;
    let scope = original_root
        .strip_prefix(&repo_root)
        .map_err(io::Error::other)?;
    let reference = request.base_ref.as_deref().unwrap_or("HEAD");
    if reference.is_empty()
        || reference.starts_with('-')
        || reference.len() > 1024
        || reference.chars().any(char::is_control)
    {
        return Err(io::Error::other("invalid isolation base ref"));
    }
    let base = checked(
        git(&repo_root).args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ]),
        "resolve isolation base",
        4096,
    )
    .await?
    .trim()
    .to_owned();
    if !matches!(base.len(), 40 | 64) || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("Git returned an invalid commit ID"));
    }
    let cache = cache_dir()?;
    // Test containment before and after directory creation to catch symlinks.
    let cache = crate::sandbox::SandboxPath::new(&repo_root)
        .map_err(io::Error::other)?
        .with_unrestricted(true)
        .resolve_for_write(cache)
        .map_err(io::Error::other)?;
    if cache.starts_with(&repo_root) {
        return Err(io::Error::other(
            "worktree cache must be outside the original repository",
        ));
    }
    let cache = make_directory(&cache)?;
    let repo_hash = sha256_hex(repo_root.as_os_str().as_encoded_bytes());
    let parent = make_directory(&cache.join(&repo_hash[..16]))?;
    let worktree_path = parent.join(id);
    if fs::symlink_metadata(&worktree_path).is_ok() {
        return Err(io::Error::other("isolation worktree path already exists"));
    }
    let cargo_target_dir = request.share_cargo_target.then(|| {
        let configured = env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
        repo_root.join(configured.unwrap_or_else(|| PathBuf::from("target")))
    });
    lease.active_root = worktree_path.join(scope);
    lease.isolation = Some(Isolation {
        repo_root,
        worktree_path,
        branch: format!("geminix/{id}"),
        base,
        export_patch_only: request.export_patch_only,
        cargo_target_dir,
    });
    Ok(lease)
}

fn cache_dir() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("GEMINIX_WORKTREE_CACHE") {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            return Ok(path);
        }
        return Err(io::Error::other(
            "GEMINIX_WORKTREE_CACHE must be an absolute path",
        ));
    }
    let base = if cfg!(target_os = "macos") {
        env::home_dir().map(|home| home.join("Library/Caches"))
    } else {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".cache")))
    };
    let base = base
        .filter(|base| base.is_absolute())
        .ok_or_else(|| io::Error::other("could not resolve the local worktree cache"))?;
    Ok(base.join("geminix/worktrees"))
}

fn isolation_git(root: &Path, runtime: &RuntimeState) -> Command {
    let mut cmd = git(root);
    let mut hooks = std::ffi::OsString::from("core.hooksPath=");
    hooks.push(strip_verbatim_prefix(runtime.hooks()));
    cmd.args([
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=Geminix",
        "-c",
        "user.email=geminix@local",
        "-c",
        "core.fsmonitor=false",
        "-c",
    ])
    .arg(hooks);
    cmd
}

pub async fn create(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    checked(
        isolation_git(&isolation.repo_root, runtime)
            .args(["worktree", "add", "--no-track", "-b", &isolation.branch])
            .arg(strip_verbatim_prefix(&isolation.worktree_path))
            .arg(&isolation.base),
        "create isolation worktree",
        16 * 1024,
    )
    .await?;
    if !lease.active_root.is_dir()
        || !fs::canonicalize(&lease.active_root)?.starts_with(&isolation.worktree_path)
    {
        return Err(io::Error::other(
            "workspace subdirectory is absent from the isolation base",
        ));
    }
    Ok(())
}

pub async fn collect(
    lease: &Lease,
    runtime: &RuntimeState,
    success: bool,
    redactor: &Redactor,
) -> io::Result<Option<IsolationResult>> {
    let Some(isolation) = &lease.isolation else {
        return Ok(None);
    };
    let mut result = IsolationResult {
        isolation_branch: isolation.branch.clone(),
        ..Default::default()
    };
    if !isolation.worktree_path.exists() {
        return Ok(Some(result));
    }
    if fs::canonicalize(&isolation.worktree_path)? != isolation.worktree_path
        || fs::canonicalize(&lease.active_root)
            .is_ok_and(|path| !path.starts_with(&isolation.worktree_path))
    {
        return Err(io::Error::other("isolated workspace changed location"));
    }
    let branch = checked(
        isolation_git(&isolation.worktree_path, runtime).args(["symbolic-ref", "--short", "HEAD"]),
        "verify isolation branch",
        4096,
    )
    .await?;
    if branch.trim() != isolation.branch {
        return Err(io::Error::other("isolated worktree HEAD changed branches"));
    }
    // Use the worktree's index to include new files in both reviewable patches
    // and commits. Runtime files are kept out of the index.
    let cwd = if lease.active_root.is_dir() {
        &lease.active_root
    } else {
        &isolation.worktree_path
    };
    checked(
        isolation_git(cwd, runtime)
            .args(["add", "-A"])
            .args(WORKTREE_OPTIONS),
        "stage isolated changes",
        16 * 1024,
    )
    .await?;
    let diff_args = [
        "diff",
        "--cached",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
    ];
    let stat = checked(
        isolation_git(cwd, runtime)
            .args(diff_args)
            .args(["--stat", &isolation.base])
            .args(WORKTREE_OPTIONS),
        "summarize isolated changes",
        64 * 1024,
    )
    .await?;
    result.diff_stat = redactor.redact(crate::redact::TextKind::Source, &stat);
    if stat.is_empty() {
        return Ok(Some(result));
    }
    if success && !isolation.export_patch_only {
        let head = checked(
            isolation_git(cwd, runtime).args(["rev-parse", "HEAD"]),
            "read isolation branch HEAD",
            4096,
        )
        .await?;
        if head.trim() == isolation.base {
            checked(
                isolation_git(cwd, runtime).args([
                    "commit",
                    "--no-verify",
                    "-m",
                    &format!("Geminix task {}", lease.task_id),
                ]),
                "commit isolated changes",
                16 * 1024,
            )
            .await?;
        } else {
            let pending = checked(
                isolation_git(cwd, runtime).args(diff_args).arg("--stat"),
                "check isolation index",
                64 * 1024,
            )
            .await?;
            if !pending.is_empty() {
                return Err(io::Error::other(
                    "isolated branch contains additional uncommitted changes",
                ));
            }
        }
        let commit = checked(
            isolation_git(cwd, runtime).args(["rev-parse", "HEAD"]),
            "read isolation commit",
            4096,
        )
        .await?
        .trim()
        .to_owned();
        if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other(
                "Git returned an invalid isolation commit ID",
            ));
        }
        result.merge_command = Some(format!("git cherry-pick {commit}"));
        result.commit_sha = Some(commit);
    } else {
        let patch = checked(
            isolation_git(cwd, runtime)
                .args(diff_args)
                .args(["--full-index", &isolation.base])
                .args(WORKTREE_OPTIONS),
            "export isolated changes",
            MAX_PATCH_BYTES,
        )
        .await?;
        let (patch, hits) = redactor.redact_diff(&patch);
        let suffix = if success { "patch" } else { "failed.patch" };
        let path = runtime
            .reports()
            .join(format!("{}.{suffix}", lease.task_id));
        if hits == 0 {
            write_atomic(&path, patch.as_bytes())?;
        } else {
            // A redacted patch is diagnostic text. Applying it would write
            // placeholders to tracked files.
            let safe =
                format!("# {hits} secret(s) redacted. This diff is for inspection only.\n{patch}");
            write_atomic(&path, safe.as_bytes())?;
        }
        result.patch_path = Some(path);
    }
    Ok(Some(result))
}

pub async fn remove(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    if isolation.worktree_path.exists() {
        if fs::canonicalize(&isolation.worktree_path)? != isolation.worktree_path {
            return Err(io::Error::other("refusing to remove a relocated worktree"));
        }
        let mut last = None;
        for delay in [0, 100, 300, 800] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            match checked(
                isolation_git(&isolation.repo_root, runtime)
                    .args(["worktree", "remove", "--force", "--"])
                    .arg(strip_verbatim_prefix(&isolation.worktree_path)),
                "remove isolation worktree",
                16 * 1024,
            )
            .await
            {
                Ok(_) => {
                    last = None;
                    break;
                }
                Err(error) => last = Some(error),
            }
        }
        if let Some(error) = last {
            return Err(error);
        }
    }
    checked(
        isolation_git(&isolation.repo_root, runtime).args(["worktree", "prune"]),
        "prune isolation worktree registration",
        16 * 1024,
    )
    .await?;
    Ok(())
}

async fn checked(cmd: &mut Command, label: &str, limit: usize) -> io::Result<String> {
    let result = run_with_capture(
        std::mem::replace(cmd, Command::new("git")),
        30_000,
        limit,
        CaptureMode::Prefix,
        CancellationToken::new(),
    )
    .await?;
    if result.exit_code != Some(0)
        || result.timed_out
        || result.cancelled
        || result.stdout_truncated
    {
        return Err(io::Error::other(format!(
            "{label} failed (exit {:?}, timed out {}, truncated {})",
            result.exit_code, result.timed_out, result.stdout_truncated
        )));
    }
    Ok(result.stdout)
}
