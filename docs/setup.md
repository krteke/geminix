# Setup, Connection & Testing Guide

> **Fork notice**: This repository is a fork of [`https://github.com/DicSeek/gemlatch`](https://github.com/DicSeek/gemlatch), repositioned as a **Linux-first** project that **only commits to Linux compatibility** (Windows is not supported).

## Prerequisites

- **Rust Toolchain**: Rust `1.96+` (Edition `2024`; required only when building from source — prebuilt releases do not need Rust).
- **Public HTTPS Tunnel CLI**: [ngrok](https://ngrok.com/) (**recommended** — includes a free static domain on signup and avoids Cloudflare rate limits during frequent tool calls) or [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) in `PATH`.
- **Gemini Web Account**: English (US) UI, US region (18+), personal Google account, Gemini Apps Activity enabled, and Developer Mode (`gemini.google.com/devmode`) per [Google's Custom Connected Apps documentation](https://support.google.com/gemini/answer/17209137).
- **Subagent Delegation (optional)**: Chrome started with loopback `--remote-debugging-port=9222` and a dedicated `--user-data-dir=<path>` (since Chrome 136, the default profile silently ignores `--remote-debugging-port`; sign in once in that profile).

## Installation & Startup

### 1. Prebuilt Releases (Unpack and Run)

Download the matching archive from [GitHub Releases](https://github.com/krteke/geminix/releases/latest) (each archive contains a single top-level directory) and verify integrity with `SHA256SUMS.txt`:

| Platform | Archive | How to start |
|---|---|---|
| Linux (x86_64) | `geminix-<version>-linux-x86_64.tar.gz` | `./geminix --root <project> --allowlist ./allowlist.toml --key-file ./secret.key` |
| macOS (Apple Silicon) | `geminix-<version>-macos-aarch64.tar.gz` | `./geminix --root <project> --allowlist ./allowlist.toml --key-file ./secret.key` |

Portable & key-file note: manual CLI (`--key-file ./secret.key`, or omitted to default to `secret.key` next to the binary) **auto-generates** a 256-bit key file on first run (`0600` permissions).

**Two tunnel paths**:
- **30-second tryout (no signup)**: install `cloudflared` for instant Quick Tunnels (note: the URL changes on each restart).
- **Long-term static URL (recommended)**: install `ngrok` (`ngrok config add-authtoken <token>`). Free ngrok accounts include 1 permanent static domain.

### 2. Build from Source (Optional)

```bash
git clone https://github.com/krteke/geminix.git
cd geminix
cargo build --release --locked
```

Produces `target/release/geminix` (Linux/macOS).

### 3. Examples: Which File Is for What

| Directory | Audience & Role | Files |
|---|---|---|
| `examples/` | **Opt-in delegation & allowlist templates** — copied/adapted for host agents (Claude Code / Cursor / Antigravity) | `dispatch-delegate.sh`, `delegation-rule*.md`, `allowlist.*.toml` (see [examples/README.md](../examples/README.md)) |

Runtime artifacts (`.runtime/secret.key`, `.runtime/current-mcp-url.txt`, logs, PIDs) are stored under `.runtime/` (gitignored).

```bash
./target/release/geminix --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key --host 127.0.0.1 --port 3006
./target/release/geminix --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key --enable-delegate  # Subagent delegation (10 tools)
./target/release/geminix --unrestricted-fs --root /path/to/projects --allowlist ./allowlist.toml                              # Optional cross-directory browsing/editing without delegation
./target/release/geminix install-rule --agent antigravity --mention <AppName>                                                 # Install host-agent delegation rule (antigravity | claude | cursor)
./target/release/geminix doctor --port 3006 --cdp-port 9222                                                                   # One-command health check (add --skip-cdp for Mode 1 only)
```

Keep `--allowlist` outside `--root` (startup fails closed otherwise). If `./secret.key` does not exist yet, `geminix` auto-creates it on first run with `0600` permissions (omit `--key-file` to default to `secret.key` alongside the binary). In a second terminal, run `ngrok http 127.0.0.1:3006` (recommended) or `cloudflared tunnel --url http://127.0.0.1:3006 --no-autoupdate`, then combine `https://<your-domain>` with the 43-char key in `./secret.key`: `https://<your-domain>/mcp/<43-char-key>`.

To launch Chrome 136+ with CDP 9222 and a dedicated profile:

```bash
google-chrome --remote-debugging-port=9222 --user-data-dir="$HOME/.geminix-chrome-profile"
# use google-chrome-stable, chromium, or chromium-browser if google-chrome is unavailable
```

**Treat the full MCP URL as a password.**

## Connect in Gemini Web

1. **Set Google Account language to English (United States)** at [myaccount.google.com/language](https://myaccount.google.com/language) and reload Gemini Web.
2. **Open Developer Mode**: at [gemini.google.com](https://gemini.google.com), open the top-left sidebar and click `</> Developer Mode` under **Preferences**.
3. **Create a Custom MCP App**: paste your full `https://.../mcp/<key>` URL and select `Streamable HTTP`.
4. **Verify the discovered tool count.** Expect **8** (safe mode), **9** (`--enable-shell-exec`), **10** (`--enable-delegate`), or **11** (both). With `--enable-read-image`, each count increases by one, up to **12** tools with all three flags. Re-check the public endpoint with `geminix doctor --skip-cdp` if counts differ.
5. **Chat with `@<AppName>`**: mention `@<AppName>` **once per new conversation** to activate it (follow-up turns in the same chat do not need `@`; `geminix delegate --new-chat --mention <name>` handles activation and `--continue` skips `@`).

![Demo 1: @geminix local coding agent & official Allow/Deny card](images/demo-1-coding-agent.gif)

For host-agent subagent wiring (Chrome 136 CDP, `examples/delegation-rule*.md`, `examples/dispatch-delegate.sh`, `workspace set`), see [delegate-guide.md](delegate-guide.md).

## Troubleshooting

- **Cloudflare Quick Tunnel rate limits & conflicts**: free Quick Tunnels issue a new `*.trycloudflare.com` hostname on every restart and may hit `HTTP 429` when restarted rapidly. Prefer **ngrok's free static domain** or a **Cloudflare Named Tunnel** (`https://mcp.yourdomain.com/mcp/<key>`). Quick Tunnel also fails if `~/.cloudflared/config.yml` or `config.yaml` exists; abort without editing your config in that case.
- **Target repo `.gitignore`**: add `.mcp-trash/` to your target workspace's `.gitignore` so snapshots and `state.json` stay local.
- **Frequent Allow / Deny popups in Gemini Web**: see the [Allow / Deny popup FAQ in delegate-guide.md](delegate-guide.md#6-faq为什么-gemini-网页端会一直弹-allow--deny-授权窗口如何减少弹窗) for why Google Developer Mode prompts on writes and how to minimize popups compliantly.

## Testing & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Process-tree tests compile `tests/support/process_fixture.rs` with `rustc` at runtime, so `rustc` must be on `PATH`. For a standalone local HTTP read-only smoke test without a tunnel, use [`tests/http_smoke.py`](../tests/http_smoke.py).
