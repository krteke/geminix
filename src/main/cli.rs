use std::fs;
use std::io;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use geminix::delegate::{MAX_COMPACT_REPORT_BYTES, TaskReasoning};
use geminix::install_rule::{RuleAgent, RuleLanguage, RuleScope};
use geminix::task_bus::{
    DEFAULT_ACCEPTANCE_TIMEOUT_SEC, DEFAULT_MAX_ACCEPTANCE_RETRIES, TaskTemplate,
};

use super::AppResult;

#[derive(Parser)]
#[command(
    about = "Turn Gemini Web into a local Coding Agent & Antigravity Subagent — loopback-only Streamable HTTP MCP gateway & delegate CLI",
    version,
    subcommand_negates_reqs = true
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) command: Option<Commands>,
    /// Repeatable workspace root (`DIR` or `alias=DIR`). The first entry is the default workspace.
    /// Overrides `[gateway] workspaces` from config.toml when provided.
    #[arg(long = "root", value_name = "DIR_OR_ALIAS_EQ_DIR", value_parser = parse_root)]
    pub(super) roots: Vec<String>,
    /// Loopback bind address (127.0.0.1, ::1, or localhost; defaults to config.toml or 127.0.0.1).
    #[arg(long)]
    pub(super) host: Option<String>,
    /// Local gateway listen port (defaults to config.toml or 3006).
    #[arg(long)]
    pub(super) port: Option<u16>,
    /// Unified config.toml path (defaults to ~/.config/geminix/config.toml, outside any workspace).
    #[arg(long, global = true)]
    pub(super) config: Option<PathBuf>,
    /// Defaults to ~/.local/share/geminix/secret.key, not in the workspace.
    #[arg(long)]
    pub(super) key_file: Option<PathBuf>,
    /// Override the XDG state directory (default: ~/.local/state/geminix).
    #[arg(long)]
    pub(super) state_dir: Option<PathBuf>,
    /// Override the XDG cache directory (default: ~/.cache/geminix).
    #[arg(long)]
    pub(super) cache_dir: Option<PathBuf>,
    /// Override the XDG runtime directory (default: $XDG_RUNTIME_DIR/geminix).
    #[arg(long)]
    pub(super) runtime_dir: Option<PathBuf>,
    /// Opt into unrestricted shell_exec. Off by default (safe-by-default).
    #[arg(long)]
    pub(super) enable_shell_exec: bool,
    /// Opt into delegation task bus tools (get_pending_task, report_task_done).
    #[arg(long)]
    pub(super) enable_delegate: bool,
    /// Opt into unrestricted filesystem mode (cross-directory/absolute access;
    /// config.toml and secret.key remain protected). Off by default.
    #[arg(long)]
    pub(super) unrestricted_fs: bool,
    /// Opt into the `read_image` MCP tool for inspecting PNG/JPEG/WebP/GIF images. Off by default.
    #[arg(long)]
    pub(super) enable_read_image: bool,
    /// Repeatable extra read-only root directory for `read_image` (`DIR` or `alias=DIR`).
    #[arg(long = "read-root", value_name = "DIR_OR_ALIAS_EQ_DIR")]
    pub(super) read_roots: Vec<String>,
    /// Allow broad `extra_read_roots` (filesystem/drive/UNC roots or `$HOME`). Off by default.
    #[arg(long)]
    pub(super) allow_broad_read_root: bool,
    /// Disable pattern-based text redaction for this gateway invocation.
    #[arg(long)]
    pub(super) no_redact: bool,
    #[arg(long)]
    pub(super) rotate_key: bool,
}

pub(super) fn parse_read_root_arg(raw: &str) -> Result<geminix::sandbox::ReadRootSpec, String> {
    if raw.is_empty() {
        return Err("--read-root value cannot be empty".into());
    }
    let eq_pos = raw.find('=');
    let sep_pos = raw.find(['/', '\\']);
    if let Some(eq) = eq_pos
        && sep_pos.is_none_or(|sep| eq < sep)
    {
        let alias = &raw[..eq];
        let dir = &raw[eq + 1..];
        if alias.is_empty() || dir.is_empty() {
            return Err(format!("invalid --read-root '{raw}': expected alias=DIR"));
        }
        return Ok(geminix::sandbox::ReadRootSpec {
            alias: Some(alias.to_owned()),
            path: PathBuf::from(dir),
        });
    }
    Ok(geminix::sandbox::ReadRootSpec {
        alias: None,
        path: PathBuf::from(raw),
    })
}

#[derive(Subcommand)]
pub(super) enum Commands {
    /// Delegate a task to Gemini Web via local Chrome CDP and block until completion.
    Delegate(Box<DelegateArgs>),
    /// Wait for a delegated task and print its compact report.
    Wait {
        task_id: String,
        /// Local geminix gateway port (defaults to config.toml or 3006).
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=86400))]
        timeout: u64,
        #[arg(long, value_enum, default_value_t = CliFormat::Json)]
        format: CliFormat,
    },
    /// Execute a sequential batch queue of delegated tasks from a JSON manifest.
    DelegateBatch(DelegateBatchArgs),
    /// Manage delegated tasks or probe Chrome CDP connectivity.
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Inspect or hot-switch the active workspace root on a running local gateway.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Diagnose the local gateway, public tunnel, Chrome CDP, and Gemini Web readiness.
    Doctor(DoctorArgs),
    /// Manage the local Chromium browser instance used for Chrome CDP delegation.
    Browser {
        #[command(subcommand)]
        action: BrowserAction,
    },
    /// Install a GemiNix delegation rule for Antigravity, Claude Code, or Cursor.
    InstallRule(InstallRuleArgs),
    /// Run the local bidirectional stdio MCP control plane for host coding agents.
    McpControl {
        /// Local GemiNix gateway port (defaults to config.toml or 3006).
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Args)]
pub(super) struct InstallRuleArgs {
    #[arg(long, value_enum)]
    pub(super) agent: RuleAgent,
    /// Gemini Web tool mention, with or without a leading @.
    #[arg(long, default_value = "geminix")]
    pub(super) mention: String,
    #[arg(long, value_enum, default_value = "zh")]
    pub(super) lang: RuleLanguage,
    /// Defaults to global for Antigravity and Claude Code, project for Cursor.
    #[arg(long, value_enum)]
    pub(super) scope: Option<RuleScope>,
    /// Project directory for project scope (defaults to the working directory).
    #[arg(long)]
    pub(super) project_dir: Option<PathBuf>,
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    #[arg(long)]
    pub(super) web_model: Option<String>,
    /// Override the destination file.
    #[arg(long)]
    pub(super) output: Option<PathBuf>,
    /// Print the destination and rendered rule without writing.
    #[arg(long)]
    pub(super) dry_run: bool,
    /// Overwrite an existing Antigravity or Cursor rule.
    #[arg(long)]
    pub(super) force: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum DoctorCliFormat {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum BrowserCliFormat {
    Text,
    Json,
}

#[derive(Subcommand)]
pub(super) enum BrowserAction {
    /// Launch a detached Chromium browser with loopback CDP and a dedicated profile.
    Start(BrowserStartArgs),
}

#[derive(Args)]
pub(super) struct BrowserStartArgs {
    /// Local Chrome DevTools Protocol (CDP) port (defaults to config.toml or 9222).
    #[arg(long)]
    pub(super) cdp_port: Option<u16>,
    /// Dedicated Chrome user-data-dir (defaults to config.toml or ~/.cache/geminix/chrome-profile).
    #[arg(long)]
    pub(super) profile_dir: Option<PathBuf>,
    /// Explicit Chromium/Chrome binary path or executable name (overrides GEMINIX_BROWSER and config.toml).
    #[arg(long)]
    pub(super) browser: Option<PathBuf>,
    /// Initial URL to open when launching the browser (defaults to config.toml or https://gemini.google.com/app).
    #[arg(long)]
    pub(super) url: Option<String>,
    /// Seconds to wait for the CDP endpoint to become reachable (defaults to config.toml or 15).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=300))]
    pub(super) wait_timeout_sec: Option<u64>,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = BrowserCliFormat::Text)]
    pub(super) format: BrowserCliFormat,
}

#[derive(Args)]
pub(super) struct DoctorArgs {
    /// Local geminix gateway port (defaults to config.toml or 3006).
    #[arg(long)]
    pub(super) port: Option<u16>,
    /// Local Chrome DevTools Protocol (CDP) port (defaults to config.toml or 9222).
    #[arg(long)]
    pub(super) cdp_port: Option<u16>,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = DoctorCliFormat::Text)]
    pub(super) format: DoctorCliFormat,
    /// Skip delegate and Chrome CDP checks (verify the Mode 1 gateway and tunnel).
    #[arg(long)]
    pub(super) skip_cdp: bool,
}

#[derive(Subcommand)]
pub(super) enum WorkspaceAction {
    /// Show the current gateway workspace root, filesystem mode, and registered workspaces.
    Get {
        #[arg(long)]
        port: Option<u16>,
    },
    /// List all registered workspaces on a running local gateway.
    List {
        #[arg(long)]
        port: Option<u16>,
    },
    /// Hot-switch the default gateway workspace root when no task or write is active.
    Set {
        path: PathBuf,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Register an additional workspace on a running local gateway.
    Add {
        path: PathBuf,
        /// Optional alias ([A-Za-z0-9_-]+); defaults to the directory name.
        #[arg(long)]
        name: Option<String>,
        /// Also switch the default workspace to the newly registered one.
        #[arg(long = "default")]
        set_default: bool,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Unregister a workspace by alias from a running local gateway.
    Remove {
        name: String,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Switch the default workspace to an already-registered alias.
    Default {
        name: String,
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum CliFormat {
    Json,
    Markdown,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum CliChatMode {
    New,
    Continue,
}

#[derive(Args)]
pub(super) struct DelegateArgs {
    /// Path to a markdown/text task specification file.
    #[arg(long, conflicts_with = "prompt")]
    pub(super) task_file: Option<PathBuf>,
    /// Inline task prompt.
    #[arg(long, alias = "task-text", conflicts_with = "task_file")]
    pub(super) prompt: Option<String>,
    /// Repeatable task constraint.
    #[arg(long = "constraint")]
    pub(super) constraints: Vec<String>,
    /// Repeatable server-side acceptance command (executed on report_task_done; supports preset:<name>).
    #[arg(long = "acceptance")]
    pub(super) acceptance_commands: Vec<String>,
    /// Repeatable plain-text acceptance note (passed to Web as acceptance_criteria).
    #[arg(long = "acceptance-note")]
    pub(super) acceptance_criteria: Vec<String>,
    /// Working directory for acceptance commands (relative to workspace root, or absolute in unrestricted mode).
    #[arg(long)]
    pub(super) acceptance_cwd: Option<String>,
    /// Per-command timeout in seconds for acceptance commands (default 180, max 600).
    #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
    pub(super) acceptance_timeout_sec: u64,
    /// Maximum report_task_done attempts before acceptance gate marks task failed (default 3, range 1..=10).
    #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
    pub(super) max_acceptance_retries: u32,
    /// Task template injecting standardized instructions into get_pending_task.
    #[arg(long, value_enum)]
    pub(super) template: Option<TaskTemplate>,
    /// Repeatable workspace-relative context file hint (supports path, path:start-end, or path#symbol).
    #[arg(long = "context-file")]
    pub(super) context_files: Vec<String>,
    /// Repeatable file to attach natively to Gemini Web via CDP.
    #[arg(long = "attach", value_name = "FILE")]
    pub(super) attachments: Vec<String>,
    /// Allow attaching files outside workspace/read-roots or sensitive filenames (protected control files remain blocked).
    #[arg(long)]
    pub(super) attach_any: bool,
    /// Create a clean, repository-external worktree from HEAD (or --base-ref).
    /// Local uncommitted changes are absent from this checkout.
    #[arg(long)]
    pub(super) isolate: bool,
    /// Commit or reference from which to create the isolated worktree.
    #[arg(long, requires = "isolate")]
    pub(super) base_ref: Option<String>,
    /// Export the isolated changes as a patch instead of committing them.
    #[arg(long, requires = "isolate")]
    pub(super) export_patch_only: bool,
    /// Let isolated verification commands share the original Cargo target directory.
    #[arg(long, requires = "isolate")]
    pub(super) share_cargo_target: bool,
    /// Run the complete delegation in a background worker and return its ID.
    #[arg(long)]
    pub(super) detach: bool,
    /// Repeatable allowed workspace-relative safe_patch glob for this task.
    #[arg(long = "allow-write")]
    pub(super) allowed_write_globs: Vec<String>,
    /// Repeatable forbidden workspace-relative safe_patch glob for this task.
    #[arg(long = "forbid-write")]
    pub(super) forbidden_paths: Vec<String>,
    /// Optional review feedback for --continue rework rounds.
    #[arg(long)]
    pub(super) review_feedback: Option<String>,
    /// Local geminix gateway port (defaults to config.toml or 3006).
    #[arg(long)]
    pub(super) port: Option<u16>,
    /// Local Chrome DevTools Protocol (CDP) port (defaults to config.toml or 9222).
    #[arg(long)]
    pub(super) cdp_port: Option<u16>,
    /// Custom MCP App name to @-mention in a new Gemini Web chat (or GEMINIX_MENTION env).
    #[arg(long)]
    pub(super) mention: Option<String>,
    /// Required Gemini Web UI mode (e.g. "task" or "chat"; or GEMINIX_UI_MODE env). Fails closed if unmet.
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    /// Required Gemini Web model name(s), comma-separated or repeatable (e.g. "Helium,Hydrogen"; or GEMINIX_WEB_MODEL env). Fails closed if none match.
    #[arg(long = "web-model")]
    pub(super) web_models: Vec<String>,
    /// Reasoning level for Gemini Web Task mode (auto, everyday=Helium with Hydrogen fallback, deep=Neon).
    #[arg(long = "task-reasoning", value_enum, conflicts_with = "web_models")]
    pub(super) task_reasoning: Option<TaskReasoning>,
    /// Start a fresh Gemini Web chat (default).
    #[arg(long, conflicts_with_all = ["continue_chat", "mode"])]
    pub(super) new_chat: bool,
    /// Reuse the previous Gemini Web chat tab and skip @-mention.
    #[arg(long = "continue", conflicts_with_all = ["new_chat", "mode"])]
    pub(super) continue_chat: bool,
    /// Chat session mode (`new` or `continue`).
    #[arg(long, value_enum, conflicts_with_all = ["new_chat", "continue_chat"])]
    pub(super) mode: Option<CliChatMode>,
    /// Cancel any currently active task before submitting this one.
    #[arg(long)]
    pub(super) force: bool,
    /// Overall delegation timeout in seconds.
    #[arg(long, default_value_t = 600)]
    pub(super) timeout_sec: u64,
    /// Retained for compatibility. An Allow/Deny card always triggers an immediate exit.
    #[arg(long, default_value_t = 180)]
    pub(super) approval_timeout_sec: u64,
    /// Disable the one-time report_task_done reminder for write tasks.
    #[arg(long)]
    pub(super) no_nudge: bool,
    /// Opt into parsing a matching-task_id GEMINIX_DONE text sentinel as fallback (blocked when acceptance_commands are configured).
    #[arg(long)]
    pub(super) allow_text_sentinel: bool,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    pub(super) format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    /// Optional target workspace directory; auto-switches gateway before delegating if different.
    #[arg(long, conflicts_with = "target_dir")]
    pub(super) workspace: Option<PathBuf>,
    /// Target workspace directory for containment preflight (use with --auto-switch-workspace or --allow-cross-root).
    #[arg(long, conflicts_with = "workspace")]
    pub(super) target_dir: Option<PathBuf>,
    /// Automatically switch the gateway workspace if --target-dir is outside the current root.
    #[arg(long)]
    pub(super) auto_switch_workspace: bool,
    /// Allow running even when --target-dir is outside the gateway root (without switching).
    #[arg(long)]
    pub(super) allow_cross_root: bool,
    /// Only run gateway health and workspace preflight checks, print JSON, and exit.
    #[arg(long)]
    pub(super) check_only: bool,
    /// Optional path overriding full report JSON output (defaults to ~/.local/state/geminix/workspaces/<hash>/reports/<task_id>.json).
    #[arg(long)]
    pub(super) report_path: Option<PathBuf>,
    /// Maximum UTF-8 bytes for compact stdout report (default 3072).
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    pub(super) max_stdout_bytes: usize,
    /// Run a second independent read-only Gemini Web session to cross-review changes.
    #[arg(long)]
    pub(super) cross_review: bool,
    /// Candidate model(s) for cross-review session (defaults to --web-model).
    #[arg(long = "review-model")]
    pub(super) review_models: Vec<String>,
    /// Timeout in seconds for cross-review session (default 300).
    #[arg(long, default_value_t = 300)]
    pub(super) review_timeout_sec: u64,
    /// Exit with code 14 if cross-review finds BLOCKER or CHANGES_REQUESTED.
    #[arg(long)]
    pub(super) fail_on_review_blocker: bool,
}

#[derive(Args)]
pub(super) struct DelegateBatchArgs {
    /// Path to JSON batch manifest file.
    #[arg(long, required_unless_present = "check_only")]
    pub(super) batch_file: Option<PathBuf>,
    /// Target workspace directory for containment preflight (use with --auto-switch-workspace or --allow-cross-root).
    #[arg(long)]
    pub(super) target_dir: Option<PathBuf>,
    /// Automatically switch the gateway workspace if --target-dir is outside the current root.
    #[arg(long)]
    pub(super) auto_switch_workspace: bool,
    /// Allow running even when --target-dir is outside the gateway root (without switching).
    #[arg(long)]
    pub(super) allow_cross_root: bool,
    /// Only run gateway health and workspace preflight checks, print JSON, and exit.
    #[arg(long)]
    pub(super) check_only: bool,
    /// Local geminix gateway port (defaults to config.toml or 3006).
    #[arg(long)]
    pub(super) port: Option<u16>,
    /// Local Chrome DevTools Protocol (CDP) port (defaults to config.toml or 9222).
    #[arg(long)]
    pub(super) cdp_port: Option<u16>,
    /// Custom MCP App name to @-mention in a new Gemini Web chat (or GEMINIX_MENTION env).
    #[arg(long)]
    pub(super) mention: Option<String>,
    /// Default Gemini Web UI mode (or GEMINIX_UI_MODE env).
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    /// Default candidate Gemini Web model(s), comma-separated or repeatable (or GEMINIX_WEB_MODEL env).
    #[arg(long = "web-model")]
    pub(super) web_models: Vec<String>,
    /// Default reasoning level for Gemini Web Task mode (auto, everyday=Helium with Hydrogen fallback, deep=Neon).
    #[arg(long = "task-reasoning", value_enum, conflicts_with = "web_models")]
    pub(super) task_reasoning: Option<TaskReasoning>,
    /// Stop queue on general task failure (blocking errors always abort).
    #[arg(long)]
    pub(super) stop_on_error: bool,
    /// Maximum UTF-8 bytes for compact stdout report (default 3072).
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    pub(super) max_stdout_bytes: usize,
    /// Optional path overriding full batch report JSON output.
    #[arg(long)]
    pub(super) report_path: Option<PathBuf>,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    pub(super) format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(super) enum TaskAction {
    /// Probe Chrome CDP connection, Gemini tab, login status and DOM selectors.
    ProbeCdp {
        #[arg(long)]
        cdp_port: Option<u16>,
        #[arg(long)]
        selectors: Option<PathBuf>,
    },
    /// Inspect status and MCP heartbeat for a task (or the latest task).
    Status {
        #[arg(long)]
        port: Option<u16>,
        task_id: Option<String>,
    },
    /// Cancel an active task.
    Cancel {
        #[arg(long)]
        port: Option<u16>,
        task_id: String,
        #[arg(long)]
        abort_inflight: bool,
    },
    /// Submit a task directly to the local task bus without driving Chrome.
    Submit {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, conflicts_with = "prompt")]
        task_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "task_file")]
        prompt: Option<String>,
        #[arg(long = "constraint")]
        constraints: Vec<String>,
        #[arg(long = "acceptance")]
        acceptance_commands: Vec<String>,
        #[arg(long = "acceptance-note")]
        acceptance_criteria: Vec<String>,
        #[arg(long)]
        acceptance_cwd: Option<String>,
        #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
        acceptance_timeout_sec: u64,
        #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
        max_acceptance_retries: u32,
        #[arg(long, value_enum)]
        template: Option<TaskTemplate>,
        #[arg(long = "context-file")]
        context_files: Vec<String>,
        #[arg(long)]
        review_feedback: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

// Let an explicitly empty root reach run(), which reports it with exit(1)
// instead of clap's default parser rejecting it with exit(2).
fn parse_root(value: &str) -> Result<String, std::convert::Infallible> {
    Ok(value.to_owned())
}

pub(super) fn resolve_prompt(
    task_file: Option<PathBuf>,
    prompt: Option<String>,
) -> AppResult<String> {
    if let Some(path) = task_file {
        return Ok(fs::read_to_string(path)?);
    }
    if let Some(text) = prompt {
        return Ok(text);
    }
    Err(io::Error::other("either --task-file or --prompt must be provided").into())
}
