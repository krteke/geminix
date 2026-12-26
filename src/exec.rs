use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regex::Regex;
use thiserror::Error;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::config::{AppConfig, ConfigError, PresetConfig};
use crate::process::{Capture, CaptureMode, run_with_capture};
use crate::redact::Redactor;
use crate::sandbox::{SandboxError, SandboxPath, strip_verbatim_prefix};

pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = crate::config::DEFAULT_EXEC_TIMEOUT_MS;
pub const MAX_EXEC_TIMEOUT_MS: u64 = crate::config::MAX_EXEC_TIMEOUT_MS;
const HEAD_BYTES: usize = 4096;
const TAIL_BYTES: usize = 12 * 1024;

#[derive(Debug, Error)]
pub enum ExecError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("invalid config: {0}")]
    InvalidConfig(String),
    #[error("unknown preset: {0}")]
    UnknownPreset(String),
    #[error("execution rejected: {0}")]
    Rejected(String),
    #[error(
        "config file {0} is inside --root; the model could edit it, so keep it outside the exposed workspace"
    )]
    ConfigInsideRoot(String),
}

#[derive(Clone, Debug)]
struct Preset {
    config: PresetConfig,
    arg_pattern: Option<Regex>,
}

#[derive(Clone, Debug)]
pub struct AllowlistExecutor {
    sandbox: SandboxPath,
    presets: BTreeMap<String, Preset>,
    max_timeout_ms: u64,
    redactor: Arc<Redactor>,
    cargo_target_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecStatus {
    Pass,
    Fail,
    Cancelled,
    TimedOut,
}

#[derive(Debug)]
pub struct ExecResult {
    pub status: ExecStatus,
    pub exit_code: Option<i32>,
    pub output: String,
    pub redacted: usize,
    pub elapsed_ms: u128,
}

impl ExecResult {
    pub fn passed(&self) -> bool {
        self.status == ExecStatus::Pass
    }

    pub fn render(&self) -> String {
        format!(
            "status: {:?}; exit_code: {:?}; elapsed_ms: {}\n{}",
            self.status, self.exit_code, self.elapsed_ms, self.output
        )
    }
}

impl AllowlistExecutor {
    /// Reject a config file that lives inside the sandboxed workspace: `safe_patch`
    /// could otherwise rewrite it and grant itself new commands.
    pub fn ensure_outside_root(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
    ) -> Result<(), ExecError> {
        AppConfig::ensure_outside_root(root, config_path).map_err(|error| match error {
            ConfigError::InsideRoot(path) => ExecError::ConfigInsideRoot(path),
            other => ExecError::Config(other),
        })
    }

    /// Build a preset executor directly from a parsed [`AppConfig`].
    pub fn from_config(
        root: impl AsRef<Path>,
        config: &AppConfig,
        cli_unrestricted: bool,
        redactor: Arc<Redactor>,
    ) -> Result<Self, ExecError> {
        let unrestricted = cli_unrestricted || config.gateway.allow_unrestricted_fs;
        let mut presets = BTreeMap::new();
        for (name, preset_cfg) in &config.presets {
            validate_program(&preset_cfg.program)?;
            for argument in preset_cfg
                .fixed_args
                .iter()
                .chain(&preset_cfg.default_args)
                .chain(&preset_cfg.allowed_subcommands)
            {
                validate_argument(argument)?;
            }
            let arg_pattern = preset_cfg
                .allowed_arg_pattern
                .as_ref()
                .map(|pattern| {
                    Regex::new(&format!(r"\A(?:{pattern})\z"))
                        .map_err(|error| ExecError::InvalidConfig(format!("{name}: {error}")))
                })
                .transpose()?;
            let preset = Preset {
                config: preset_cfg.clone(),
                arg_pattern,
            };
            if !preset.config.fixed_args.is_empty() || !preset.config.default_args.is_empty() {
                let mut default_invocation = preset.config.fixed_args.clone();
                default_invocation.extend_from_slice(&preset.config.default_args);
                validate_final_args(&preset, &default_invocation)?;
            }
            presets.insert(name.clone(), preset);
        }
        Ok(Self {
            sandbox: SandboxPath::new(root)?.with_unrestricted(unrestricted),
            presets,
            max_timeout_ms: config.limits.max_timeout_ms.min(MAX_EXEC_TIMEOUT_MS),
            redactor,
            cargo_target_dir: None,
        })
    }

    /// Missing files, malformed patterns and shell presets are all startup errors.
    pub fn load(root: impl AsRef<Path>, config_path: impl AsRef<Path>) -> Result<Self, ExecError> {
        Self::load_with_unrestricted(root, config_path, false)
    }

    /// Load presets from a config.toml path with optional CLI `--unrestricted-fs` override.
    pub fn load_with_unrestricted(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
        cli_unrestricted: bool,
    ) -> Result<Self, ExecError> {
        let config = AppConfig::load(&config_path)?;
        let unrestricted = cli_unrestricted || config.gateway.allow_unrestricted_fs;
        if !unrestricted {
            Self::ensure_outside_root(root.as_ref(), config_path.as_ref())?;
        }
        let redactor = Arc::new(
            Redactor::new(&config.redaction, Some(root.as_ref()))
                .map_err(|error| ExecError::InvalidConfig(error.to_string()))?,
        );
        Self::from_config(root, &config, cli_unrestricted, redactor)
    }

    pub fn max_timeout_ms(&self) -> u64 {
        self.max_timeout_ms
    }

    pub(crate) fn set_redactor(&mut self, redactor: Arc<Redactor>) {
        self.redactor = redactor;
    }

    pub(crate) fn set_cargo_target_dir(&mut self, directory: Option<PathBuf>) {
        self.cargo_target_dir = directory;
    }

    pub fn validate(&self, preset: &str, args: &[String]) -> Result<(), ExecError> {
        self.prepare(preset, args).map(|_| ())
    }

    /// Verify-on-write must be explicitly authorized as read-only, and callable
    /// without any arguments supplied by the model.
    pub fn validate_verify(&self, name: &str) -> Result<(), ExecError> {
        self.validate_readonly(name, &[])
    }

    pub fn validate_readonly(&self, name: &str, args: &[String]) -> Result<(), ExecError> {
        let preset = self
            .presets
            .get(name)
            .ok_or_else(|| ExecError::UnknownPreset(name.into()))?;
        if !preset.config.read_only {
            return Err(ExecError::Rejected(format!(
                "preset {name} is not marked read_only"
            )));
        }
        self.validate(name, args)
    }

    pub async fn execute(
        &self,
        name: &str,
        args: &[String],
        timeout_ms: Option<u64>,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        self.execute_in(name, args, None, timeout_ms, cancel_token)
            .await
    }

    pub async fn execute_in(
        &self,
        name: &str,
        args: &[String],
        subpath: Option<&str>,
        timeout_ms: Option<u64>,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let workdir = crate::shell::resolve_cwd_with_sandbox(&self.sandbox, subpath)?;
        self.execute_in_dir(name, args, &workdir, timeout_ms, cancel_token)
            .await
    }

    pub(crate) async fn execute_in_dir(
        &self,
        name: &str,
        args: &[String],
        workdir: &Path,
        timeout_ms: Option<u64>,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let timeout_ms = timeout_ms
            .unwrap_or(self.max_timeout_ms)
            .min(self.max_timeout_ms);
        self.execute_inner(name, args, workdir, timeout_ms, cancel_token)
            .await
    }

    pub async fn execute_with_override(
        &self,
        name: &str,
        args: &[String],
        workdir_override: Option<&Path>,
        timeout_ms_override: u64,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let default_workdir;
        let workdir = match workdir_override {
            Some(dir) => dir,
            None => {
                default_workdir = self.sandbox.resolve_existing(".")?;
                &default_workdir
            }
        };
        self.execute_inner(name, args, workdir, timeout_ms_override, cancel_token)
            .await
    }

    async fn execute_inner(
        &self,
        name: &str,
        args: &[String],
        workdir: &Path,
        timeout_ms: u64,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let (preset, final_args) = self.prepare(name, args)?;
        if timeout_ms == 0 {
            return Err(ExecError::Rejected("timeout_ms must be positive".into()));
        }
        if cancel_token.is_cancelled() {
            return Ok(ExecResult {
                status: ExecStatus::Cancelled,
                exit_code: None,
                output: String::new(),
                redacted: 0,
                elapsed_ms: 0,
            });
        }
        let mut command = Command::new(&preset.program);
        command
            .args(&final_args)
            .current_dir(strip_verbatim_prefix(workdir))
            .env("GIT_PAGER", "")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("CARGO_TERM_COLOR", "never");
        if let Some(target) = &self.cargo_target_dir {
            command.env("CARGO_TARGET_DIR", strip_verbatim_prefix(target));
        }
        let mut proc_res = run_with_capture(
            command,
            timeout_ms,
            1024 * 1024,
            CaptureMode::HeadTail,
            cancel_token,
        )
        .await?;
        let redacted = self
            .redactor
            .filter_process(crate::redact::TextKind::Output, &mut proc_res);
        let status = if proc_res.cancelled {
            ExecStatus::Cancelled
        } else if proc_res.timed_out {
            ExecStatus::TimedOut
        } else if proc_res.exit_code == Some(0) {
            ExecStatus::Pass
        } else {
            ExecStatus::Fail
        };
        let mut capture = Capture::with_head_tail(HEAD_BYTES, TAIL_BYTES);
        capture.push(proc_res.stdout.as_bytes());
        if !proc_res.stderr.is_empty() {
            if !proc_res.stdout.is_empty() && !proc_res.stdout.ends_with('\n') {
                capture.push(b"\n");
            }
            capture.push(proc_res.stderr.as_bytes());
        }
        let (output, _) = capture.finish();
        Ok(ExecResult {
            status,
            exit_code: proc_res.exit_code,
            output,
            redacted,
            elapsed_ms: u128::from(proc_res.duration_ms),
        })
    }

    fn prepare(
        &self,
        name: &str,
        args: &[String],
    ) -> Result<(&PresetConfig, Vec<String>), ExecError> {
        let preset = self
            .presets
            .get(name)
            .ok_or_else(|| ExecError::UnknownPreset(name.into()))?;
        let extra_allowed = preset
            .config
            .allow_extra_args
            .unwrap_or(!preset.config.allowed_subcommands.is_empty());
        if !args.is_empty() && !extra_allowed {
            return Err(ExecError::Rejected(format!(
                "preset {name} does not allow extra arguments"
            )));
        }
        let mut final_args = preset.config.fixed_args.clone();
        if args.is_empty() {
            final_args.extend_from_slice(&preset.config.default_args);
        } else {
            final_args.extend_from_slice(args);
        }
        validate_final_args(preset, &final_args)?;
        // Never invoke git's external diff/text conversion helpers.
        if program_name(&preset.config.program) == "git"
            && matches!(final_args.first().map(String::as_str), Some("diff" | "log"))
        {
            final_args.splice(1..1, ["--no-ext-diff".into(), "--no-textconv".into()]);
        }
        Ok((&preset.config, final_args))
    }
}

fn program_name(program: &str) -> String {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

fn validate_program(program: &str) -> Result<(), ExecError> {
    let name = program_name(program);
    let blocked = [
        "cmd",
        "command.com",
        "powershell",
        "powershell_ise",
        "pwsh",
        "sh",
        "bash",
        "dash",
        "zsh",
        "ksh",
        "fish",
        "csh",
        "tcsh",
        "wsl",
        "env",
        "busybox",
        "nu",
        "sash",
    ];
    if program.trim().is_empty()
        || program != program.trim()
        || program
            .chars()
            .any(|c| c.is_control() || "|&;><$`\"".contains(c))
        || blocked.contains(&name.as_str())
        || [".bat", ".cmd", ".ps1", ".sh"]
            .iter()
            .any(|ext| name.ends_with(ext))
    {
        return Err(ExecError::InvalidConfig(format!(
            "shell/interpreter program is forbidden: {program}"
        )));
    }
    Ok(())
}

fn validate_argument(argument: &str) -> Result<(), ExecError> {
    if argument
        .chars()
        .any(|c| c.is_control() || "|&;><$`".contains(c))
    {
        return Err(ExecError::Rejected(format!(
            "forbidden argument: {argument:?}"
        )));
    }
    Ok(())
}

fn validate_final_args(preset: &Preset, args: &[String]) -> Result<(), ExecError> {
    for arg in args {
        validate_argument(arg)?;
        if preset
            .arg_pattern
            .as_ref()
            .is_some_and(|pattern| !pattern.is_match(arg))
        {
            return Err(ExecError::Rejected(format!(
                "argument does not match allowed_arg_pattern: {arg:?}"
            )));
        }
    }
    if !preset.config.allowed_subcommands.is_empty()
        && !args
            .first()
            .is_some_and(|arg| preset.config.allowed_subcommands.contains(arg))
    {
        return Err(ExecError::Rejected(
            "subcommand is not in allowed_subcommands".into(),
        ));
    }
    if program_name(&preset.config.program) == "git" && preset.config.read_only {
        validate_readonly_git(args)?;
    }
    Ok(())
}

fn validate_readonly_git(args: &[String]) -> Result<(), ExecError> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(ExecError::Rejected(
            "git needs a read-only subcommand".into(),
        ));
    };
    let allowed: &[&str] = match command {
        "status" => &[
            "--short",
            "-s",
            "--branch",
            "-b",
            "--porcelain",
            "--porcelain=v1",
            "--",
            ".",
        ],
        "diff" => &[
            "--stat",
            "--shortstat",
            "--numstat",
            "--name-only",
            "--name-status",
            "--cached",
            "--staged",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            ".",
        ],
        "log" => &[
            "--oneline",
            "--stat",
            "--no-decorate",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            ".",
        ],
        "branch" => &[
            "--list",
            "-a",
            "--all",
            "-r",
            "--remotes",
            "-v",
            "-vv",
            "--show-current",
        ],
        _ => {
            return Err(ExecError::Rejected(
                "git subcommand is not read-only".into(),
            ));
        }
    };
    if args[1..].iter().any(|arg| !allowed.contains(&arg.as_str())) {
        return Err(ExecError::Rejected(
            "git read-only preset rejects mutating or unapproved options/operands".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::tempdir;

    // Tests keep the config outside the sandbox root, as the loader enforces.
    fn config(source: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let path = temp.path().join("config.toml");
        fs::write(&path, source).unwrap();
        (temp, root, path)
    }

    #[test]
    fn rejects_missing_malformed_and_shell_presets_at_startup() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        assert!(AllowlistExecutor::load(&root, temp.path().join("missing")).is_err());
        for source in [
            "broken = [",
            "[presets.bad]\nprogram='cmd.exe'",
            "[presets.bad]\nprogram='C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe'",
            "[presets.bad]\nprogram='sh'",
            "[presets.bad]\nprogram='test.cmd'",
            "[presets.bad]\nprogram='cargo'\nallowed_arg_pattern='['",
        ] {
            let (_temp, root, path) = config(source);
            assert!(AllowlistExecutor::load(&root, path).is_err(), "{source}");
        }
    }

    #[test]
    fn rejects_config_inside_the_sandboxed_root() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("nested")).unwrap();
        let inside = root.join("nested").join("config.toml");
        fs::write(&inside, include_str!("../config.toml")).unwrap();
        assert!(matches!(
            AllowlistExecutor::load(&root, &inside),
            Err(ExecError::ConfigInsideRoot(_))
        ));
        // The root itself is canonicalized, so a non-canonical --root is not a bypass.
        let non_canonical_root = root.join("nested").join("..");
        assert!(AllowlistExecutor::load(non_canonical_root, &inside).is_err());
        let outside = temp.path().join("config.toml");
        fs::write(&outside, include_str!("../config.toml")).unwrap();
        assert!(AllowlistExecutor::load(&root, &outside).is_ok());
    }

    #[test]
    fn rejects_unknown_presets_subcommands_injection_and_git_mutations() {
        let (_temp, root, path) = config(include_str!("../config.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate("cmd", &[]).is_err());
        assert!(
            executor
                .validate("cargo_check", &["--help".into()])
                .is_err()
        );
        assert!(
            executor
                .validate("git_readonly", &["reset".into(), "--hard".into()])
                .is_err()
        );
        for bad in [
            "a|b", "a&b", "a;b", ">file", "<file", "$HOME", "`id`", "a\nb", "a/b",
        ] {
            assert!(
                executor.validate("cargo_test", &[bad.into()]).is_err(),
                "{bad}"
            );
        }
        for args in [
            vec!["branch", "new"],
            vec!["branch", "-D", "main"],
            vec!["diff", "--output=file"],
            vec!["diff", "--ext-diff"],
        ] {
            assert!(
                executor
                    .validate(
                        "git_readonly",
                        &args.into_iter().map(str::to_owned).collect::<Vec<_>>()
                    )
                    .is_err()
            );
        }
        assert!(
            executor
                .validate("cargo_test", &["some_test::name".into()])
                .is_ok()
        );
        assert!(
            executor
                .validate("git_readonly", &["status".into(), "--short".into()])
                .is_ok()
        );
        assert!(executor.validate_verify("cargo_check").is_ok());
        assert!(executor.validate_verify("cargo_test").is_err());
    }

    #[test]
    fn shipped_config_is_read_only_and_omits_writable_presets() {
        let (_temp, root, path) = config(include_str!("../config.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        for name in ["cargo_any", "git_any"] {
            assert!(
                executor.validate(name, &[]).is_err(),
                "{name} must not ship"
            );
        }
        for name in ["cargo_check", "git_readonly"] {
            assert!(executor.validate_readonly(name, &[]).is_ok(), "{name}");
        }
        assert!(executor.validate_verify("cargo_test").is_err());
        assert!(
            executor
                .validate("cargo_test", &["some_test::name".into()])
                .is_ok()
        );
    }

    #[test]
    fn writable_development_presets_keep_subcommand_and_verifier_boundaries() {
        let (_temp, root, path) = config(include_str!("../examples/presets.example.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(executor.max_timeout_ms, 18_000);
        for (name, defaults) in [
            ("cargo_any", vec!["check", "--message-format=short"]),
            ("git_any", vec!["status", "--short"]),
        ] {
            assert_eq!(executor.prepare(name, &[]).unwrap().1, defaults);
            assert!(executor.validate_verify(name).is_err());
            assert!(executor.validate_readonly(name, &[]).is_err());
            for bad in [
                "a|b", "a&b", "a;b", ">file", "<file", "$HOME", "`id`", "a\nb",
            ] {
                assert!(executor.validate(name, &[bad.into()]).is_err());
                let command = if name == "cargo_any" {
                    "test"
                } else {
                    "status"
                };
                assert!(
                    executor
                        .validate(name, &[command.into(), bad.into()])
                        .is_err()
                );
            }
        }
        for command in ["build", "check", "clippy", "fmt", "run", "test"] {
            assert!(executor.validate("cargo_any", &[command.into()]).is_ok());
        }
        for args in [
            vec!["build", "--release"],
            vec!["fmt", "--", "--check"],
            vec!["clippy", "--", "-D", "warnings"],
            vec!["test", "--manifest-path", "目录 with spaces/Cargo.toml"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(executor.validate("cargo_any", &args).is_ok());
        }
        for command in [
            "status",
            "diff",
            "log",
            "show",
            "branch",
            "add",
            "commit",
            "switch",
            "checkout",
            "restore",
            "stash",
            "merge",
            "rebase",
            "rev-parse",
            "ls-files",
            "ls-tree",
            "blame",
            "describe",
            "tag",
        ] {
            assert!(executor.validate("git_any", &[command.into()]).is_ok());
        }
        assert!(
            executor
                .validate(
                    "git_any",
                    &["commit".into(), "-m".into(), "test message".into()]
                )
                .is_ok()
        );
        for command in ["install", "publish", "clean", "not-a-command"] {
            assert!(executor.validate("cargo_any", &[command.into()]).is_err());
        }
        for command in [
            "push",
            "pull",
            "fetch",
            "reset",
            "clean",
            "config",
            "not-a-command",
        ] {
            assert!(executor.validate("git_any", &[command.into()]).is_err());
        }
        assert!(
            executor
                .validate("git_any", &["-C".into(), "..".into(), "status".into()])
                .is_err()
        );
        // The opt-in example file contains only writable presets.
        assert!(executor.validate_verify("cargo_any").is_err());
        assert!(executor.validate_verify("git_any").is_err());
        assert!(executor.validate("cargo_any", &[]).is_ok());
        assert!(executor.validate("git_any", &[]).is_ok());
    }

    #[test]
    fn git_readonly_defaults_preserve_explicit_commands() {
        let (_temp, root, path) = config(include_str!("../config.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate_verify("git_readonly").is_ok());
        assert_eq!(
            executor.prepare("git_readonly", &[]).unwrap().1,
            ["status", "--short"]
        );
        for (args, expected) in [
            (vec!["status", "--short"], vec!["status", "--short"]),
            (
                vec!["diff", "--stat"],
                vec!["diff", "--no-ext-diff", "--no-textconv", "--stat"],
            ),
            (
                vec!["log", "--oneline"],
                vec!["log", "--no-ext-diff", "--no-textconv", "--oneline"],
            ),
            (vec!["branch", "--list"], vec!["branch", "--list"]),
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(executor.prepare("git_readonly", &args).unwrap().1, expected);
        }
        assert!(
            executor
                .validate("git_readonly", &["status".into(), "& whoami".into()])
                .is_err()
        );
    }

    #[test]
    fn default_arguments_are_validated_at_startup() {
        for defaults in [
            "['reset', '--hard']",
            "['branch', '-D', 'main']",
            "['status', '& whoami']",
            "['status', '--output=file']",
        ] {
            let source = format!(
                "[presets.git_readonly]\nprogram='git'\nread_only=true\nallowed_subcommands=['status','diff','branch']\ndefault_args={defaults}\n"
            );
            let (_temp, root, path) = config(&source);
            assert!(AllowlistExecutor::load(&root, path).is_err(), "{source}");
        }
        let (_temp, root, path) = config(
            "[presets.git]\nprogram='git'\nread_only=true\nallowed_subcommands=['status']\ndefault_args=['status','--short']\nallowed_arg_pattern='status'\n",
        );
        assert!(AllowlistExecutor::load(&root, path).is_err());
    }

    #[test]
    fn defaults_extend_fixed_arguments_but_do_not_authorize_extra_arguments() {
        let (_temp, root, path) = config(
            "[presets.check]\nprogram='cargo'\nfixed_args=['check']\ndefault_args=['--message-format=short']\nread_only=true\nallow_extra_args=false\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(
            executor.prepare("check", &[]).unwrap().1,
            ["check", "--message-format=short"]
        );
        assert!(executor.validate("check", &["--help".into()]).is_err());
        assert!(executor.validate_verify("check").is_ok());
    }

    #[test]
    fn subcommand_presets_without_defaults_still_require_arguments() {
        let (_temp, root, path) = config(
            "[presets.git]\nprogram='git'\nread_only=true\nallowed_subcommands=['status']\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate_verify("git").is_err());
        assert!(executor.validate("git", &["status".into()]).is_ok());
    }

    #[test]
    fn config_respects_custom_timeout_and_rejects_above_max_limit() {
        let (_temp, root, path) = config(
            "[limits]\nmax_timeout_ms = 60000\n[presets.version]\nprogram='rustc'\nfixed_args=['--version']\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(executor.max_timeout_ms(), 60_000);

        let (_temp2, root2, path2) = config(
            "[limits]\nmax_timeout_ms = 999999\n[presets.version]\nprogram='rustc'\nfixed_args=['--version']\n",
        );
        assert!(AllowlistExecutor::load(&root2, path2).is_err());
    }

    #[test]
    fn retains_exact_head_and_tail_with_bounded_memory() {
        let mut capture = Capture::with_head_tail(HEAD_BYTES, TAIL_BYTES);
        capture.push(&vec![b'A'; HEAD_BYTES]);
        capture.push(&vec![b'B'; 30_000]);
        capture.push(&vec![b'Z'; TAIL_BYTES]);
        let (output, omitted) = capture.finish();
        assert_eq!(omitted, 30_000);
        assert!(output.starts_with(&"A".repeat(HEAD_BYTES)));
        assert!(output.contains("30000 bytes omitted"));
        assert!(output.ends_with(&"Z".repeat(TAIL_BYTES)));
    }

    #[test]
    fn bundled_config_examples_load_cleanly() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();

        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "config.toml",
                &["cargo_check", "git_readonly"],
                &["cargo_test"],
            ),
            (
                "examples/presets.example.toml",
                &[
                    "ruff_check",
                    "mypy_check",
                    "tsc_check",
                    "eslint_check",
                    "go_vet",
                ],
                &[
                    "pytest_run",
                    "vitest_run",
                    "npm_test",
                    "go_test",
                    "cargo_any",
                    "git_any",
                ],
            ),
        ];

        for (rel_path, readonly_presets, writable_presets) in cases {
            let config_path = manifest_dir.join(rel_path);
            let executor = AllowlistExecutor::load(&root, &config_path)
                .unwrap_or_else(|err| panic!("failed to load {rel_path}: {err}"));
            for preset in *readonly_presets {
                assert!(
                    executor.validate_verify(preset).is_ok(),
                    "{rel_path}: expected {preset} to be valid verify target"
                );
            }
            for preset in *writable_presets {
                assert!(
                    executor.validate_verify(preset).is_err(),
                    "{rel_path}: expected {preset} to be rejected as verify target"
                );
                assert!(
                    executor.validate(preset, &[]).is_ok(),
                    "{rel_path}: expected {preset} default invocation to validate"
                );
            }
        }
    }

    #[tokio::test]
    async fn execute_strips_verbatim_workdir_and_runs_via_process_supervisor() {
        let (_temp, root, path) = config(
            "[presets.rustc_ver]\nprogram='rustc'\nfixed_args=['--version']\nread_only=true\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        let verbatim_root = if cfg!(windows) {
            let stripped = strip_verbatim_prefix(&root);
            PathBuf::from(format!(r"\\?\{}", stripped.display()))
        } else {
            root.clone()
        };
        let res = executor
            .execute_with_override(
                "rustc_ver",
                &[],
                Some(&verbatim_root),
                5_000,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(res.passed(), "expected pass: {}", res.render());
        assert_eq!(res.exit_code, Some(0));
        assert!(res.output.contains("rustc"), "output: {}", res.output);
    }

    #[test]
    fn python_config_blocks_mutating_flags_and_allows_source_paths() {
        let (_temp, root, path) = config(include_str!("../examples/presets.example.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();

        assert!(executor.validate("ruff_check", &["--fix".into()]).is_err());
        assert!(
            executor
                .validate("ruff_check", &["--unsafe-fixes".into()])
                .is_err()
        );
        assert!(
            executor
                .validate("ruff_check", &["src/app.py".into()])
                .is_ok()
        );

        assert!(
            executor
                .validate("mypy_check", &["--install-types".into()])
                .is_err()
        );
        assert!(
            executor
                .validate("mypy_check", &["src/app.py".into()])
                .is_ok()
        );
    }

    #[test]
    fn config_parses_read_image_and_extra_read_roots_array_and_table() {
        let array_src = r#"
[gateway]
allow_read_image = true
extra_read_roots = ["D:/Shots", "E:/Refs"]
"#;
        let cfg1 = AppConfig::parse(array_src).unwrap();
        assert!(cfg1.gateway.allow_read_image);
        assert_eq!(
            cfg1.gateway.extra_read_roots,
            vec![
                crate::sandbox::ReadRootSpec {
                    alias: None,
                    path: PathBuf::from("D:/Shots"),
                },
                crate::sandbox::ReadRootSpec {
                    alias: None,
                    path: PathBuf::from("E:/Refs"),
                },
            ]
        );

        let table_src = r#"
[gateway]
allow_read_image = false

[gateway.extra_read_roots]
shots = "D:/Shots"
refs = "E:/Refs"
"#;
        let cfg2 = AppConfig::parse(table_src).unwrap();
        assert!(!cfg2.gateway.allow_read_image);
        assert_eq!(
            cfg2.gateway.extra_read_roots,
            vec![
                crate::sandbox::ReadRootSpec {
                    alias: Some("refs".into()),
                    path: PathBuf::from("E:/Refs"),
                },
                crate::sandbox::ReadRootSpec {
                    alias: Some("shots".into()),
                    path: PathBuf::from("D:/Shots"),
                },
            ]
        );
    }
}
