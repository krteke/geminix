---
trigger: always_on
description: "Quota-first orchestration rule: reserve the host agent for planning, task specs, and lightweight acceptance while delegating heavy reading, multi-file edits, and build/test loops to Gemini Web via GemiNix."
---
# GemiNix Token-Saving 5-Rule Delegation Template

> **One-command install (recommended)**: Run from your GemiNix root directory:
> ```bash
> geminix install-rule --agent antigravity --mention <YourAppName>
> ```
> Also supports `--agent claude` and `--agent cursor`, writing to the target rule location with your app mention and invoking `geminix` directly from `PATH`.
>
> **Bidirectional Control-Plane MCP (Recommended)**: Register `geminix mcp-control` as a local stdio MCP server (physically isolated from Gemini Web's `/mcp/<key>` data plane) to use `delegate_start`, `delegate_wait`, `delegate_status`, `delegate_nudge`, and `delegate_cancel` without tearing down suspended approval sessions.

## 1. Turn Threshold (Direct Execution vs. Delegation)

- **Do it yourself**:
  - Tasks solvable in `<= 2` tool calls;
  - Local environment/process setup, tricky async race conditions, or any subtask that already failed `2` rework rounds;
  - **Read-only evaluation / architectural judgment tasks** where the host model needs a first-hand mental model for trade-offs.
- **Delegate to Gemini Web**: Tasks requiring `>= 3` tool calls — broad codebase reconnaissance, multi-file refactoring, batch unit test generation, or systematic documentation updates.

## 2. Two-Phase Funnel (Zero-Popup Recon -> Targeted Build + Server Acceptance Gate)

1. **Phase 1 (Read-Only Recon)**: Pass `--template recon` so Gemini Web uses only `workspace_snapshot` / `code_outline` / `code_search` / `batch_read` to map exact paths, line numbers, and edge cases with zero Allow popups.
2. **Phase 2 (Targeted Implementation)**: Pass `--template build` (or `test`) with `--acceptance` server-side acceptance commands. Instruct Gemini Web to batch edits into minimal `safe_patch` calls; if local acceptance fails, GemiNix automatically bounces the error back to Gemini Web until it passes or exhausts retries.

## 3. Prefer Bidirectional Control-Plane MCP; Fallback to Single-Turn CLI Dispatch

### Mode A (Recommended): `geminix mcp-control`

1. Call `delegate_start` (uses gateway-supervised `approval_policy="suspend"` and returns `task_id` immediately).
2. Call `delegate_wait(task_id, after_seq, timeout_sec=45)` to observe progress.
3. When status is `awaiting_human` or `tool_budget_paused` (`can_resume: true`), **do not cancel, do not re-submit, and do not launch `mode="continue"`** — notify the user to approve via the desktop notification (`notify-rust` Allow button) or Chrome, then call `delegate_wait` again with the same `task_id` and updated `after_seq`.

### Mode B (CLI Fallback): Single-Turn Write + Dispatch

Combine writing the UTF-8 task file and running `geminix delegate` into **one shell command** (0 orchestrator tokens spent while waiting; **never** split file creation and dispatch into separate turns, and **never** poll in the background):

```bash
# Linux (Bash): heredoc write + dispatch in one command
mkdir -p .geminix
cat <<'EOF' > .geminix/task.md
# Task Goal
...
EOF
geminix delegate --task-file .geminix/task.md --target-dir "$(pwd)" --mode new --template recon --mention <YourAppName> --auto-switch-workspace --ui-mode task --web-model "Pro,Thinking"

# Build + acceptance gate + cross-review + fallback models
geminix delegate --task-file .geminix/build.md --target-dir "$(pwd)" --mode new --template build --acceptance "preset:cargo_check" --acceptance "cargo test --locked" --cross-review --fail-on-review-blocker --mention <YourAppName> --auto-switch-workspace --ui-mode task --web-model "Pro,Thinking"

# Sequential batch queue (wakes orchestrator only once when all finish)
geminix delegate-batch --batch-file .geminix/batch.json --target-dir "$(pwd)" --auto-switch-workspace --stop-on-error --mention <YourAppName> --web-model "Pro,Thinking"
```

- Use `--isolate` for an isolated git worktree. For background dispatch, pass `--detach` and wait with `geminix wait <task_id>`.

## 4. Layered Verification, Factual State & 2-Round Circuit Breaker

1. **Read the compact JSON first (`<= 3 KiB`)**: Inspect `status`, `exit_code`, `web_state`, `can_resume`, `can_continue`, `recommended_action`, `changed_files`, `acceptance_passed`/`acceptance_summary`, `risk_points`, and `review`. Full details are persisted at `report_path` (`$XDG_STATE_HOME/geminix/workspaces/<hash>/reports/<task_id>.json`) — open only on demand.
2. **Strictly distinguish resuming a suspended wait vs. `--mode continue`**:
   - `can_resume: true` (task still live or suspended on approval/tool budget): resume via `delegate_wait` or `geminix wait <task_id>`; **never** pass `--mode continue`;
   - `can_continue: true` (finished, non-isolated, non-dirty chat): safe to reuse the chat via `--mode continue`;
   - **Never** blindly pass `--mode continue` or `--force` on an unquiesced dirty tab (`web_state: "dirty"`), a live/suspended task, or an `--isolate` task (`can_continue: false`); start fresh with `--mode new`.
3. **Use `--cross-review` for high-risk changes**: Prefer `--cross-review --fail-on-review-blocker` to let a second read-only session inspect the diff.
4. **2-round circuit breaker**: Cap rework for any subtask at `2` rounds; if round 2 still fails acceptance, stop delegating and finish locally.

## 5. Exit Codes, Quota Protection & Allow Card Red Lines

| Exit Code | Status | Action |
| :---: | :--- | :--- |
| `0` | `completed` | Proceed to layered verification |
| `1` | `local_error` | Fix CLI arguments or local script preflight |
| `2` | `failed` | Inspect `summary` / `blockers` / `acceptance_summary` (full `acceptance_history` at `report_path`); rework or trip circuit breaker |
| `3` | `needs_input` | Surface `questions` to user; clarify via `--mode continue` only when `can_continue: true` |
| `4` | `needs_human` | Ask user to resolve Google login, captcha, or Allow/Deny card; resume suspended tasks via `delegate_wait` when `can_resume: true` |
| `5` | `timed_out` | Split task smaller or increase `--timeout-sec`, then start `--mode new` (never continue a dirty tab) |
| `6` | `cancelled` | Task was cancelled (`delegate_cancel` / `task cancel` / Ctrl+C) |
| `7` | `completed_unreported` | Web stopped generating without `report_task_done`; inspect `web_reply_excerpt` and continue only if `can_continue: true` |
| **`10`** | **`gateway_unreachable`** | **STOP immediately! Never fall back to burning host tokens on large tasks** — ask the user to start the Mode 2 gateway (`geminix --enable-delegate`) |
| `11` | `workspace_conflict` / `outside_gateway_root` | Check active task lock and `/local/tabs` leases or pass `--auto-switch-workspace`; never blindly pass `--force` |
| `12` | `cdp_unavailable` | Check Chrome `--remote-debugging-port=9222` and login state |
| `13` | `gate_mismatch` | Check active Gemini Web `--ui-mode` or `--web-model` |
| `14` | `review_rejected` | `--cross-review` found `BLOCKER` or `CHANGES_REQUESTED`; rework from `review` |
| `15` | `rate_limited` | Wait for the model cooldown indicated by `retry_after_sec` |

> **Exit Code `10` Stop-and-Notify Rule**: If dispatch returns exit code `10` (`gateway_unreachable` or `delegate_disabled`), **never fall back to executing heavy reading or multi-file edits on the host agent**; stop immediately and ask the user to start the Mode 2 gateway (`geminix --enable-delegate`).
>
> **Allow Card & Security Red Lines**: **Never auto-click or bypass Allow/Deny cards**, never bypass Google login or captcha prompts, and never print `secret.key` or full private MCP URLs.
