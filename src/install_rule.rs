use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf, absolute};

use clap::ValueEnum;
use tempfile::NamedTempFile;

const CLAUDE_START: &str = "<!-- GEMINIX_DELEGATION_RULE:START -->";
const CLAUDE_END: &str = "<!-- GEMINIX_DELEGATION_RULE:END -->";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RuleAgent {
    Antigravity,
    Claude,
    Cursor,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RuleLanguage {
    Zh,
    En,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RuleScope {
    Global,
    Project,
}

#[derive(Debug)]
pub struct InstallRuleOptions {
    pub agent: RuleAgent,
    pub mention: String,
    pub lang: RuleLanguage,
    pub scope: Option<RuleScope>,
    pub project_dir: Option<PathBuf>,
    pub ui_mode: Option<String>,
    pub web_model: Option<String>,
    pub output: Option<PathBuf>,
    pub dry_run: bool,
    pub force: bool,
}

pub fn run_install_rule(opts: InstallRuleOptions) -> i32 {
    opts.run()
}

impl InstallRuleOptions {
    pub fn run(self) -> i32 {
        match self.install(&mut io::stdout().lock()) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("geminix install-rule: {err}");
                1
            }
        }
    }

    fn install(&self, stdout: &mut impl Write) -> io::Result<()> {
        let target = self.resolve_target()?;
        guard_runtime_credentials(&target)?;
        let rule = self.render()?;
        if self.dry_run {
            write!(stdout, "Target: {}\n\n{rule}", target.display())
        } else {
            write_rule(&target, self.agent, &rule, self.force).map_err(|err| {
                io::Error::new(err.kind(), format!("{}: {err}", target.display()))
            })?;
            writeln!(
                stdout,
                "Installed GemiNix delegation rule at {}",
                target.display()
            )
        }
    }

    fn resolve_target(&self) -> io::Result<PathBuf> {
        if let Some(path) = &self.output {
            return absolute(path);
        }

        let scope = self.scope.unwrap_or(match self.agent {
            RuleAgent::Cursor => RuleScope::Project,
            RuleAgent::Antigravity | RuleAgent::Claude => RuleScope::Global,
        });
        Ok(match scope {
            RuleScope::Global => match self.agent {
                RuleAgent::Antigravity => home_dir()?
                    .join(".gemini")
                    .join("config")
                    .join("rules")
                    .join("geminix-delegation.md"),
                RuleAgent::Claude => home_dir()?.join(".claude").join("CLAUDE.md"),
                RuleAgent::Cursor => {
                    return Err(io::Error::other(
                        "Cursor rules are project-scoped under .cursor/rules/. Use --scope project or pass --output <path>.",
                    ));
                }
            },
            RuleScope::Project => {
                let base = match &self.project_dir {
                    Some(path) => absolute(path)?,
                    None => env::current_dir()?,
                };
                match self.agent {
                    RuleAgent::Antigravity => base
                        .join(".agents")
                        .join("rules")
                        .join("geminix-delegation.md"),
                    RuleAgent::Claude => base.join("CLAUDE.md"),
                    RuleAgent::Cursor => base
                        .join(".cursor")
                        .join("rules")
                        .join("geminix-delegation.mdc"),
                }
            }
        })
    }

    fn render(&self) -> io::Result<String> {
        let mention = validate_arg("--mention", &self.mention)?;
        let mention = validate_arg("--mention", mention.strip_prefix('@').unwrap_or(mention))?;
        let mention = shell_literal(mention);
        let (recon, acceptance, review, continuation, mut dispatch) = (
            "--template recon",
            "--acceptance",
            "--cross-review",
            "--mode continue",
            format!(
                "geminix delegate --task-file \"$task_file\" --target-dir \"$PWD\" --mode new --template build --acceptance '<check-command>' --mention {mention} --auto-switch-workspace"
            ),
        );
        for (option, value) in [
            ("--ui-mode", self.ui_mode.as_deref()),
            ("--web-model", self.web_model.as_deref()),
        ] {
            if let Some(value) = value {
                dispatch.push_str(&format!(
                    " {option} {}",
                    shell_literal(validate_arg(option, value)?)
                ));
            }
        }

        let (description, task_text) = match self.lang {
            RuleLanguage::Zh => (
                "将多步工程任务委派给 Gemini Web，并在本地验收。",
                "按侦察结果实施指定变更。写明范围、约束和验收标准。",
            ),
            RuleLanguage::En => (
                "Delegate multi-step engineering tasks to Gemini Web and verify them locally.",
                "Implement the scoped change from recon. State the scope, constraints, and acceptance criteria.",
            ),
        };
        let snippet = format!(
            r#"```bash
(
  task_file=$(mktemp) || exit
  trap 'rm -f -- "$task_file"' EXIT
  cat >"$task_file" <<'GEMINIX_TASK' || exit
{task_text}
GEMINIX_TASK
  {dispatch}
)
```"#
        );
        let body = match self.lang {
            RuleLanguage::Zh => format!(
                r#"# GemiNix 委派规则

## 任务分流

- `<= 2` 次工具调用可完成的任务和需要亲自做出的架构判断，由主 Agent 直接处理。
- `>= 3` 次工具调用的代码勘察、多文件修改或构建测试，委派给 Gemini Web。

## 两阶段委派

1. 用 `{recon}` 做只读侦察（0 次 Allow 弹窗），记录文件、行号和边界条件。
2. 用 `build` 模板提交聚焦的实现任务，以 `{acceptance}` 指定网关执行的本地验收命令。把修改合并到尽量少的 `safe_patch` 调用中。

## 优先使用双向控制面 MCP（`geminix mcp-control`）

1. 已接入本地控制面 MCP（`geminix mcp-control`）时，优先用 `delegate_start` 启动任务，并用 `delegate_wait(task_id, after_seq, timeout_sec=45)` 持续观察；按需使用 `delegate_status`、`delegate_nudge`、`delegate_cancel`。
2. 遇到 `awaiting_human` 或 `tool_budget_paused`（`can_resume: true`）时，**不要终止任务，也不要重新派单或使用 `{continuation}`**——通知用户在桌面通知或 Chrome 中点击 Allow 后，用同一个 `task_id` 和最新 `after_seq` 再次调用 `delegate_wait` 无缝接回。
3. 未接入控制面 MCP 时，在单次终端调用中写入 UTF-8 任务文件并调用 `geminix delegate`，等待紧凑 JSON 返回，禁止轮询。侦察阶段使用 `{recon}` 并省略 `{acceptance}`。

{snippet}

## 分层验收、事实状态与两轮熔断

1. 先看 `<= 3 KiB` 的 JSON，重点检查 `status`、`exit_code`、`web_state`、`can_resume`、`can_continue`、`recommended_action`、`changed_files`、`acceptance_passed`、`acceptance_summary`、`risk_points` 和 `review`。按需读取 `report_path` 中的完整报告。
2. 严格区分**恢复挂起等待**（`can_resume: true` → `delegate_wait` / `geminix wait`）与**续聊返工**（仅在 `can_continue: true` 时使用 `{continuation}`）。
3. **严禁**对未止血的脏会话（`web_state: "dirty"`）、挂起中的任务或 `--isolate` 任务盲目使用 `{continuation}` 或 `--force`；脏会话或隔离任务需开启新会话（`--mode new`）。
4. 高风险变更启用 `{review}`，让第二个只读会话检查差异。同一子任务最多返工 2 轮，第二轮仍未通过验收时停止委派，由主 Agent 接管收尾。

## 退出码与人工授权

| 退出码 | 状态 | 处理方式 |
| --- | --- | --- |
| `0` | `completed` | 进入分层验收 |
| `1` | `local_error` | 检查参数和本地前置条件 |
| `2` | `failed` | 查看 `summary`、`blockers` 和验收结果 |
| `3` | `needs_input` | 提请用户澄清；若 `can_continue: true` 可续聊补充条件 |
| `4` | `needs_human` | 请用户处理登录、验证码或 Allow/Deny 卡片；挂起任务按 `can_resume` 接回等待 |
| `5` | `timed_out` | 缩小任务范围或调整超时后开新会话（`--mode new`） |
| `6` | `cancelled` | 确认任务已取消 |
| `7` | `completed_unreported` | 查看 `web_reply_excerpt`，按 `can_continue` 决定续聊或新开 |
| **`10`** | **`gateway_unreachable`** | **立即停止（STOP），请用户启动启用委派的网关。禁止静默回退到主 Agent 并消耗其配额执行大型任务。** |
| `11` | `workspace_conflict` / `outside_gateway_root` | 检查网关工作区和运行中的任务，禁止盲目 `--force` |
| `12` | `cdp_unavailable` | 检查 Chrome 调试端口和登录状态 |
| `13` | `gate_mismatch` | 核对 Gemini Web 界面模式和模型 |
| `14` | `review_rejected` | 根据审查意见返工 |
| `15` | `rate_limited` | 按 `retry_after_sec` 等待模型冷却后再试 |

禁止绕过 Allow/Deny 卡片或自动点击 Allow。登录、验证码及授权决定由用户本人处理。禁止打印 `secret.key` 的内容。
"#
            ),
            RuleLanguage::En => format!(
                r#"# GemiNix delegation rule

## Turn threshold

- Handle tasks needing `<= 2` tool calls and first-hand architectural judgments directly.
- Delegate tasks needing `>= 3` tool calls, such as broad code reconnaissance, multi-file edits, or build and test work, to Gemini Web.

## Two-phase funnel

1. Run `{recon}` for read-only reconnaissance (0 Allow popups). Capture paths, line numbers, and edge cases.
2. Use the `build` template for the scoped implementation and `{acceptance}` for commands the gateway runs locally. Batch edits into as few `safe_patch` calls as practical.

## Prefer bidirectional control-plane MCP (`geminix mcp-control`)

1. When `geminix mcp-control` is configured, prefer `delegate_start` followed by `delegate_wait(task_id, after_seq, timeout_sec=45)` (plus `delegate_status`, `delegate_nudge`, `delegate_cancel` as needed).
2. When a task pauses in `awaiting_human` or `tool_budget_paused` (`can_resume: true`), **do not cancel it and do not launch `{continuation}`** — notify the user to approve via the desktop notification or Chrome, then call `delegate_wait` again with the same `task_id` and updated `after_seq`.
3. Without the control-plane MCP, write the UTF-8 task file and run `geminix delegate` in one terminal call, waiting for its compact JSON result without polling. For recon, use `{recon}` and omit `{acceptance}`.

{snippet}

## Layered verification, factual state, and 2-round circuit breaker

1. Read the `<= 3 KiB` JSON first. Check `status`, `exit_code`, `web_state`, `can_resume`, `can_continue`, `recommended_action`, `changed_files`, `acceptance_passed`, `acceptance_summary`, `risk_points`, and `review`. Open the full report at `report_path` on demand.
2. Strictly distinguish **resuming a suspended wait** (`can_resume: true` -> `delegate_wait` / `geminix wait`) from **continuing a finished chat** (`{continuation}`, allowed ONLY when `can_continue: true`).
3. **Never** blindly run `{continuation}` or `--force` on an unquiesced dirty tab (`web_state: "dirty"`), a live/suspended task, or an `--isolate` task (`can_continue: false`); start a fresh chat (`--mode new`) instead.
4. Use `{review}` on high-risk changes so a second read-only session checks the diff. Cap rework at 2 rounds per subtask; if the second round still fails acceptance, stop delegating and finish locally.

## Exit codes and human approval

| Exit code | Status | Action |
| --- | --- | --- |
| `0` | `completed` | Proceed to layered verification |
| `1` | `local_error` | Check arguments and local preflight |
| `2` | `failed` | Inspect `summary`, `blockers`, and acceptance results |
| `3` | `needs_input` | Ask the user or clarify with `{continuation}` when `can_continue: true` |
| `4` | `needs_human` | Ask the user to handle sign-in, CAPTCHA, or an Allow/Deny card; resume suspended tasks via `delegate_wait` when `can_resume: true` |
| `5` | `timed_out` | Narrow the task or adjust the timeout and start `--mode new` |
| `6` | `cancelled` | Confirm the cancellation |
| `7` | `completed_unreported` | Inspect `web_reply_excerpt` and follow up only if `can_continue: true` |
| **`10`** | **`gateway_unreachable`** | **STOP and ask the user to start the gateway with delegation enabled. Never silently fall back to spending host quota on a large task.** |
| `11` | `workspace_conflict` / `outside_gateway_root` | Check the gateway workspace and active tasks; never blindly pass `--force` |
| `12` | `cdp_unavailable` | Check the Chrome debugging port and sign-in state |
| `13` | `gate_mismatch` | Check Gemini Web's UI mode and model |
| `14` | `review_rejected` | Rework based on review findings |
| `15` | `rate_limited` | Wait for the model cooldown indicated by `retry_after_sec` |

Never bypass Allow/Deny cards or auto-click Allow. The user handles sign-in, CAPTCHA, and approval decisions. Never print the contents of `secret.key`.
"#
            ),
        };
        Ok(match self.agent {
            RuleAgent::Antigravity => {
                format!("---\ntrigger: always_on\ndescription: \"{description}\"\n---\n{body}")
            }
            RuleAgent::Claude => format!("{CLAUDE_START}\n{body}{CLAUDE_END}\n"),
            RuleAgent::Cursor => {
                format!("---\ndescription: \"{description}\"\nalwaysApply: true\n---\n{body}")
            }
        })
    }
}

fn home_dir() -> io::Result<PathBuf> {
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            io::Error::other("home directory unavailable. Set HOME, or pass --output <path>.")
        })?;
    absolute(home)
}

fn guard_runtime_credentials(path: &Path) -> io::Result<()> {
    fn is_reserved_control_file(path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                ["secret.key", "allowlist.toml"]
                    .iter()
                    .any(|reserved| name.eq_ignore_ascii_case(reserved))
            })
    }
    let resolved = fs::canonicalize(path).ok();
    let check_paths = [Some(path), resolved.as_deref()];
    if check_paths
        .into_iter()
        .flatten()
        .any(is_reserved_control_file)
    {
        return Err(io::Error::other(
            "gateway control or credential files cannot be used as rule paths",
        ));
    }
    if let Ok(app_paths) = crate::paths::AppPaths::resolve() {
        let protected = app_paths.protected_dirs();
        if check_paths.into_iter().flatten().any(|candidate| {
            protected.iter().any(|dir| {
                candidate.starts_with(dir)
                    || fs::canonicalize(dir)
                        .is_ok_and(|canon_dir| candidate.starts_with(&canon_dir))
            })
        }) {
            return Err(io::Error::other(
                "gateway control or credential directories cannot be used as rule paths",
            ));
        }
    }
    Ok(())
}

fn write_rule(target: &Path, agent: RuleAgent, rule: &str, force: bool) -> io::Result<()> {
    let existing = match fs::read(target) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let content = match (agent, existing.as_deref()) {
        (RuleAgent::Claude, Some(bytes)) => {
            let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
            merge_claude_rule(text, rule)?
        }
        (_, Some(bytes)) if bytes == rule.as_bytes() => return Ok(()),
        (_, Some(_)) if !force => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "an existing rule differs from the generated rule. Pass --force to overwrite it",
            ));
        }
        _ => rule.to_owned(),
    };
    if existing.as_deref() == Some(content.as_bytes()) {
        return Ok(());
    }

    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("rule path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(content.as_bytes())?;
    if existing.is_some() {
        temporary
            .as_file()
            .set_permissions(fs::metadata(target)?.permissions())?;
    }
    if existing.is_some() || (force && agent != RuleAgent::Claude) {
        temporary.persist(target)?;
    } else {
        temporary.persist_noclobber(target)?;
    }
    Ok(())
}

fn merge_claude_rule(existing: &str, rule: &str) -> io::Result<String> {
    let crlf = existing.contains("\r\n");
    let newline = if crlf { "\r\n" } else { "\n" };
    let rendered = if crlf {
        rule.replace('\n', "\r\n")
    } else {
        rule.to_owned()
    };
    let block = rendered.trim_end_matches(['\r', '\n']);
    let mut starts = existing.match_indices(CLAUDE_START);
    let mut ends = existing.match_indices(CLAUDE_END);
    match (starts.next(), ends.next()) {
        (Some((start, _)), Some((end, _)))
            if start < end && starts.next().is_none() && ends.next().is_none() =>
        {
            Ok(format!(
                "{}{block}{}",
                &existing[..start],
                &existing[end + CLAUDE_END.len()..]
            ))
        }
        (None, None) => {
            let mut combined = existing.to_owned();
            if !existing.is_empty() {
                if !existing.ends_with('\n') {
                    combined.push_str(newline);
                }
                if !existing.ends_with("\n\n") && !existing.ends_with("\n\r\n") {
                    combined.push_str(newline);
                }
            }
            combined.push_str(&rendered);
            Ok(combined)
        }
        _ => Err(io::Error::other(
            "Claude rule markers are incomplete, out of order, or repeated. Fix the markers before installing",
        )),
    }
}

fn unsafe_line_char(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}')
}

fn validate_arg<'a>(option: &str, value: &'a str) -> io::Result<&'a str> {
    if value.chars().any(|ch| {
        unsafe_line_char(ch)
            || matches!(
                ch,
                '\'' | '"' | '‘' | '’' | '‚' | '‛' | '“' | '”' | '„' | '‟'
            )
    }) {
        return Err(io::Error::other(format!(
            "{option} must not contain control characters, line breaks, or quotes"
        )));
    }
    let value = value.trim();
    if value.is_empty() {
        return Err(io::Error::other(format!("{option} must not be empty")));
    }
    Ok(value)
}

fn shell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn options(agent: RuleAgent, dir: &Path) -> InstallRuleOptions {
        InstallRuleOptions {
            agent,
            mention: "geminix".into(),
            lang: RuleLanguage::Zh,
            scope: None,
            project_dir: Some(dir.into()),
            ui_mode: None,
            web_model: None,
            output: None,
            dry_run: false,
            force: false,
        }
    }

    #[test]
    fn renders_each_agent_in_both_languages_with_native_dispatch_flags() {
        let dir = tempdir().unwrap();
        for agent in [RuleAgent::Antigravity, RuleAgent::Claude, RuleAgent::Cursor] {
            for (lang, heading) in [
                (RuleLanguage::Zh, "# GemiNix 委派规则"),
                (RuleLanguage::En, "# GemiNix delegation rule"),
            ] {
                let mut opts = options(agent, dir.path());
                opts.lang = lang;
                opts.mention = " @MY ".into();
                opts.ui_mode = Some("task".into());
                opts.web_model = Some("Pro,Thinking".into());
                let rule = opts.render().unwrap();

                match agent {
                    RuleAgent::Antigravity => {
                        assert!(rule.starts_with("---\ntrigger: always_on\ndescription: \""));
                        assert!(!rule.contains("alwaysApply:"));
                    }
                    RuleAgent::Claude => {
                        assert!(rule.starts_with(&format!("{CLAUDE_START}\n{heading}")));
                        assert!(rule.ends_with(&format!("{CLAUDE_END}\n")));
                        assert!(!rule.contains("\n---\n"));
                    }
                    RuleAgent::Cursor => {
                        assert!(rule.starts_with("---\ndescription: \""));
                        assert!(rule.contains("\nalwaysApply: true\n---\n"));
                        assert!(!rule.contains("trigger:"));
                    }
                }
                let [
                    task_file,
                    mention,
                    auto_switch_workspace,
                    ui_mode,
                    web_model,
                    cross_review,
                    acceptance,
                ] = [
                    "--task-file",
                    "--mention",
                    "--auto-switch-workspace",
                    "--ui-mode",
                    "--web-model",
                    "--cross-review",
                    "--acceptance",
                ];
                for expected in [
                    heading,
                    "geminix delegate",
                    &format!(
                        "{mention} 'MY' {auto_switch_workspace} {ui_mode} 'task' {web_model} 'Pro,Thinking'"
                    ),
                    task_file,
                    cross_review,
                    acceptance,
                    "`<= 2`",
                    "`>= 3`",
                    "`<= 3 KiB`",
                    "`report_path`",
                    "**`10`**",
                    "`gateway_unreachable`",
                    "| `15` | `rate_limited` |",
                    "STOP",
                    "Allow/Deny",
                    "`secret.key`",
                    "geminix mcp-control",
                    "delegate_wait",
                    "`can_resume`",
                    "`can_continue`",
                    "`web_state`",
                    "`--isolate`",
                ] {
                    assert!(rule.contains(expected), "missing {expected}");
                }
                assert!(!rule.contains("@MY"));
            }
        }
    }

    #[test]
    fn validates_snippet_arguments_before_writing() {
        let dir = tempdir().unwrap();
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.mention = "@".into();
        let err = opts.install(&mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("--mention"));
        for bad in [
            "a\nb",
            "a\rb",
            "a\tb",
            "a\u{007f}b",
            "a'b",
            "a\"b",
            "a’b",
            "a\u{2028}b",
        ] {
            for option in ["--mention", "--ui-mode", "--web-model"] {
                let mut opts = options(RuleAgent::Cursor, dir.path());
                match option {
                    "--mention" => opts.mention = bad.into(),
                    "--ui-mode" => opts.ui_mode = Some(bad.into()),
                    _ => opts.web_model = Some(bad.into()),
                }
                let err = opts.install(&mut Vec::new()).unwrap_err();
                assert!(err.to_string().contains(option));
            }
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn resolves_global_destinations_with_native_separators() {
        let dir = tempdir().unwrap();
        let home = home_dir().unwrap();
        for (agent, expected) in [
            (
                RuleAgent::Antigravity,
                home.join(".gemini")
                    .join("config")
                    .join("rules")
                    .join("geminix-delegation.md"),
            ),
            (RuleAgent::Claude, home.join(".claude").join("CLAUDE.md")),
        ] {
            let opts = options(agent, dir.path());
            assert_eq!(
                opts.resolve_target().unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
    }

    #[test]
    fn resolves_project_destinations_and_cursor_override() {
        let dir = tempdir().unwrap();
        for (agent, expected) in [
            (
                RuleAgent::Antigravity,
                dir.path()
                    .join(".agents")
                    .join("rules")
                    .join("geminix-delegation.md"),
            ),
            (RuleAgent::Claude, dir.path().join("CLAUDE.md")),
            (
                RuleAgent::Cursor,
                dir.path()
                    .join(".cursor")
                    .join("rules")
                    .join("geminix-delegation.mdc"),
            ),
        ] {
            let mut opts = options(agent, dir.path());
            if agent != RuleAgent::Cursor {
                opts.scope = Some(RuleScope::Project);
            }
            assert_eq!(
                opts.resolve_target().unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.scope = Some(RuleScope::Global);
        let err = opts.install(&mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains(".cursor/rules/"));
        assert!(err.to_string().contains("--output"));
        let override_path = dir.path().join("override.mdc");
        opts.output = Some(override_path.clone());
        assert_eq!(opts.resolve_target().unwrap(), override_path);
    }

    #[test]
    fn claude_appends_idempotently_and_updates_only_its_block() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let mut opts = options(RuleAgent::Claude, dir.path());
        opts.output = Some(path.clone());
        let prefix = "# User instructions\r\n\r\nKeep these trailing spaces.  ";
        fs::write(&path, prefix).unwrap();

        opts.install(&mut Vec::new()).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert!(first.starts_with(&format!("{prefix}\r\n\r\n{CLAUDE_START}\r\n")));
        assert!(first.ends_with(&format!("{CLAUDE_END}\r\n")));
        opts.install(&mut Vec::new()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), first);

        let suffix = "\r\n# More user instructions\n";
        fs::write(&path, format!("{first}{suffix}")).unwrap();
        opts.lang = RuleLanguage::En;
        opts.install(&mut Vec::new()).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.starts_with(&format!(
            "{prefix}\r\n\r\n{CLAUDE_START}\r\n# GemiNix delegation rule\r\n"
        )));
        assert!(updated.ends_with(&format!("{CLAUDE_END}\r\n{suffix}")));
        assert_eq!(updated.matches(CLAUDE_START).count(), 1);
        assert_eq!(updated.matches(CLAUDE_END).count(), 1);
    }

    #[test]
    fn claude_preserves_unpaired_reversed_and_repeated_markers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let mut opts = options(RuleAgent::Claude, dir.path());
        opts.output = Some(path.clone());
        opts.force = true;
        for text in [
            CLAUDE_START.to_owned(),
            CLAUDE_END.to_owned(),
            format!("{CLAUDE_END}\nuser text\n{CLAUDE_START}"),
            format!("{CLAUDE_START}\n{CLAUDE_START}\n{CLAUDE_END}"),
        ] {
            fs::write(&path, &text).unwrap();
            assert!(
                opts.install(&mut Vec::new())
                    .unwrap_err()
                    .to_string()
                    .contains("markers")
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn standalone_rules_require_force_for_different_existing_content() {
        let dir = tempdir().unwrap();
        for agent in [RuleAgent::Antigravity, RuleAgent::Cursor] {
            let mut opts = options(agent, dir.path());
            let path = dir.path().join(format!("{agent:?}.md"));
            opts.output = Some(path.clone());
            fs::write(&path, "editor's rule\n").unwrap();

            let err = opts.install(&mut Vec::new()).unwrap_err();
            assert!(err.to_string().contains("--force"));
            assert_eq!(fs::read_to_string(&path).unwrap(), "editor's rule\n");

            opts.force = true;
            opts.install(&mut Vec::new()).unwrap();
            let expected = opts.render().unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
            opts.force = false;
            opts.install(&mut Vec::new()).unwrap();
        }
    }

    #[test]
    fn dry_run_prints_target_and_rule_without_creating_parent() {
        let dir = tempdir().unwrap();
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.dry_run = true;
        let mut output = Vec::new();
        opts.install(&mut output).unwrap();
        let target = opts.resolve_target().unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.starts_with(&format!("Target: {}\n\n---\n", target.display())));
        assert!(output.contains("alwaysApply: true"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
