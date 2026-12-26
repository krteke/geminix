[简体中文](README.zh-CN.md) | **English**

# GemiNix

[![CI](https://github.com/krteke/geminix/actions/workflows/ci.yml/badge.svg)](https://github.com/krteke/geminix/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/krteke/geminix?sort=semver)](https://github.com/krteke/geminix/releases/latest)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

> **Fork notice**: This repository is a fork of [`https://github.com/DicSeek/gemlatch`](https://github.com/DicSeek/gemlatch), repositioned as a **Linux-first** project that **only commits to Linux compatibility** (Windows is not supported).

Let Claude Code, Cursor, or Antigravity delegate heavy repo work to Gemini Web while spending `0` host tokens waiting — or use Gemini Web directly as your local Coding Agent via official MCP Developer Mode.

## Prerequisites

GemiNix relies on Google's official Custom MCP Apps / Gemini Apps Developer Mode ([gemini.google.com/devmode](https://gemini.google.com/devmode)). Per Google's requirements, **all four** are mandatory or the Developer Mode entry stays hidden:

1. **Gemini / Google Account UI language set to English** (`English` / `United States`).
2. **Account and network in the US region, age 18+.**
3. **Personal Google account only** (Google Workspace business/education accounts are not supported).
4. **Gemini Apps Activity / History enabled.**

Google also requires a **public HTTPS Streamable HTTP** endpoint (MCP `2025-03-26`–`2025-11-25`) — direct `localhost` URLs and legacy SSE are not accepted, so pair GemiNix with an HTTPS tunnel (`ngrok` recommended, or `cloudflared`). Optional `delegate` mode additionally requires Chrome launched with `--remote-debugging-port=9222` and a separate `--user-data-dir` (required since Chrome 136).

## Installation

Download the archive for your platform from [GitHub Releases](https://github.com/krteke/geminix/releases/latest), extract it, and run:

```bash
# Linux — auto-creates ~/.config/geminix/config.toml and ~/.local/share/geminix/secret.key (0600) on first run
./geminix --root /path/to/your/project
```

For building from source (`Rust 1.96+`) and tunnel setup, see [docs/setup.md](docs/setup.md).

## Quick Start

1. **Expose the gateway over HTTPS**: start `geminix` (port `3006`) and run `ngrok http 127.0.0.1:3006` (or `cloudflared tunnel --url http://127.0.0.1:3006`), then combine your domain with the auto-generated 43-char key in `~/.local/share/geminix/secret.key` (or custom `--key-file`): `https://<your-domain>/mcp/<key>`.
2. **Open Developer Mode in Gemini Web**: switch your Google account language to English (US), open [gemini.google.com](https://gemini.google.com), and click `</> Developer Mode` in the sidebar under **Preferences**.
3. **Register the Custom MCP App**: paste your full `https://.../mcp/<key>` URL, select `Streamable HTTP`, and save — confirm **9 tools** appear by default (`10` with `--enable-shell-exec`, `11` with `--enable-delegate`, up to `13` with `--enable-read-image`).
4. **Run your first local Coding Agent task**: open a new Gemini Web chat, mention `@<Your App Name>` once (not needed on follow-up turns in the same chat), and ask Gemini to inspect your repo with `workspace_snapshot` or `code_outline`. Mutating tools trigger Gemini's native **Allow / Deny** card.
5. **Run your first subagent task (optional)**: start with `--enable-delegate`, launch Chrome with `--remote-debugging-port=9222 --user-data-dir=<dir>` (signed in to Gemini), and run `geminix delegate --task-file task.md --mention <AppName> --new-chat --format json`.
6. **Wire up your host agent for automatic delegation**: run `geminix install-rule --agent antigravity --mention <AppName>` (also supports `claude` / `cursor` — writes the rule file with resolved absolute paths and app name), then **start a new chat** in your host agent so it loads the rule automatically (the first time you switch from 9 to 11 tools, refresh/save the app once in Developer Mode).

> [!IMPORTANT]
>
> - **You must mention `@<Your App Name>` to invoke MCP tools**: in Gemini Web, include `@<Your App Name>` (the exact Custom MCP App name you registered in Developer Mode) in the **first message of every new chat** to activate GemiNix tools; follow-up turns in the same chat do not need `@`. In `delegate` / `install-rule`, pass the same name without `@` via `--mention <AppName>`.
> - **Host-agent auto-delegation requires installing the rule + opening a new chat**: after running Step 6 (`geminix install-rule`), open a new conversation in Antigravity, Claude Code, or Cursor for automatic delegation to take effect.

> **Troubleshooting**: For Mode 1 (Local Coding Agent), run `geminix doctor --skip-cdp` to check the local gateway (verify the public HTTPS tunnel by requesting `https://<your-domain>/mcp/<key>`); for Mode 2 (`--enable-delegate`), run `geminix doctor` for an end-to-end check.

## Two Modes

### Local Coding Agent (Default Safe Mode)

Chat with Gemini Web about your local repo over official Streamable HTTP MCP with zero browser automation. The default mode exposes **9 sandboxed tools** under `--root`, including file creation with `safe_patch` (`create: true`), batch binary-safe `mkdir`/`move`/`copy` (including across registered workspaces) with `file_ops`, allowlisted commands with `scoped_exec`, and atomic snapshot restoration with `rollback_last`. Use `geminix workspace set <dir>` to switch projects without a restart. See [docs/reference.md](docs/reference.md).

- **Protocol-safe secret redaction** runs by default and is configured under `[redaction]` in `config.toml`. Read tools refuse to open sensitive files such as `.env*`, `id_rsa*`, `*.pem`, and `*.key` by default. `safe_patch` rejects writes that introduce `[REDACTED` placeholders.
- **Write fences** in `safe_patch` enforce `allowed_write_globs` and `forbidden_paths`. For **optimistic concurrency**, pass the 16 hex digits from a `batch_read` `sha256:<16hex>` header as `expected_sha256` to reject stale edits before the batch writes.
- **External read-only roots** configured with `--read-root <alias=DIR>` now cover `workspace_snapshot`, `code_outline`, `code_search`, and `batch_read`. Clients that render MCP `ImageContent` can also use `--enable-read-image` to opt in to `read_image` for these roots.
- **Declaration ranges** in `code_outline` show 1-based `Lstart-Lend` lines for Rust and TS/TSX using pure Rust parsers with zero C dependencies. `git_diff` adds a budgeted **`[SYMBOL SUMMARY]`** that flags public API changes.
- **Deterministic preflight** with `workspace_snapshot(include_preflight=true)` checks Git state, project manifests and lockfiles, and CI workflow triggers without invoking a shell.

### Subagent Delegation (`--enable-delegate`)

This mode adds `get_pending_task`, `report_task_done`, and loopback Chrome CDP for single-command delegation from Claude Code, Cursor, or Antigravity. `geminix delegate --attach <FILE>` sends local images, PDFs, or documents directly to Gemini Web. Tool calls use official MCP, and the host receives a JSON report of up to 3 KiB while spending `0` tokens waiting. The signed-in browser handles credentials. Sign-in blocks, CAPTCHA, and Allow/Deny timeouts return `needs_human` (exit code `4`). Run `geminix doctor` to check the gateway, delegation, Chrome CDP, and Gemini Web readiness. See [docs/delegate-guide.md](docs/delegate-guide.md).

- **Worktree isolation** in v0.6.0 uses `--isolate` to create a clean `git worktree` under `$XDG_CACHE_HOME/geminix/worktrees/` from `HEAD` or `--base-ref`. Use `--export-patch-only` to export a patch or `--share-cargo-target` to reuse the original Cargo build directory. When the task commits changes, the report includes `isolation_branch`, `commit_sha`, and a `git cherry-pick` command. Failed-task patches are saved under `$XDG_STATE_HOME/geminix/ports/<port>/reports/`.
- **Detached execution** with `--detach` returns a task ID and worker PID. `geminix wait <task_id>` reads the report over loopback with `0` host tokens spent waiting. The gateway recovers orphaned leases after a crash.
- **Per-task write fences** from `--allow-write` and `--forbid-write` further constrain `safe_patch` alongside the gateway's write fences.
- **Global model cooldowns** persist across workspaces. A rate-limited dispatch returns `rate_limited` (exit code `15`) with `retry_after_sec`.

## Documentation

| Document                                                       | Description                                                                                                                                                                            |
| -------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [docs/setup.md](docs/setup.md)                                 | Prebuilt archives, source builds, ngrok/cloudflared, Gemini Web connection, testing, and troubleshooting                                                                               |
| [docs/reference.md](docs/reference.md)                         | Dual-mode architecture, 9 default and 4 opt-in tools, unified `config.toml` (`[gateway]`, `[limits]`, `[file_ops]`, `[browser]`, `[delegate]`, `[presets]`), secret redaction, write fences, CAS, symbol summaries, and preflight |
| [docs/delegate-guide.md](docs/delegate-guide.md)               | Chrome 136 CDP setup, `--ui-mode` and `--web-model` gates, acceptance, cross-review, batch queues, `--isolate`, `--detach` and `wait`, exit codes including `15`, and `selectors.toml` |
| [docs/internal/cdp-findings.md](docs/internal/cdp-findings.md) | Internal developer reference: Chrome CDP contract and DOM selector baseline                                                                                                            |
| [examples/README.md](examples/README.md)                       | Reference multi-language `[presets.*]` snippets (`presets.example.toml`) and host-agent delegation rule templates                                                                  |
| [CHANGELOG.md](CHANGELOG.md)                                   | Release history and version-by-version changes                                                                                                                                         |

## Ecosystem

| Project     | Role                                                                                                                                         |
| ----------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| GemiNix     | Single-binary MCP gateway for local coding and multimodal Gemini Web delegation (Linux-first fork of GemLatch).                              |
| GemLatch    | Upstream project. [DicSeek/gemlatch](https://github.com/DicSeek/gemlatch)                                                                    |
| OrchRuntime | SQLite-backed DAG scheduling for concurrent Codex and GemiNix tasks. [DicSeek/orch-runtime](https://github.com/DicSeek/orch-runtime)         |
| tracejit    | Deterministic repository preflight, encrypted traces, and release compliance gates. [DicSeek/tracejit](https://github.com/DicSeek/tracejit)  |
| mergetx     | Rust declaration-level three-way merges, Cargo validation, and atomic Git ref updates. [DicSeek/mergetx](https://github.com/DicSeek/mergetx) |

## License

GNU GPLv3 (`GPL-3.0-only`) — see [LICENSE](LICENSE).
