# Architecture, Tools, Configuration & Security Reference

## Architecture & Modes

GemiNix is a single Rust binary (`rmcp` + `axum` + `tokio` + `syn` + `ignore`) that exposes a stateless Streamable HTTP MCP gateway (`2025-11-25` and `2025-03-26`) usable with **any codebase** (Python, TypeScript/JS, Go, Rust, C++, etc.). On `initialize`, `SERVER_INSTRUCTIONS` is automatically injected into the model context.

```mermaid
flowchart TD
    USR["Mode 1: Direct @mention chat in gemini.google.com"] -->|"Read / Patch / Verify / Rollback"| WEB
    AG["Mode 2: Host Agent (Claude Code / Cursor / Antigravity)"] -->|"geminix delegate (0 tokens waiting)"| BUS["Local Task Bus & Loopback Chrome CDP (127.0.0.1:9222)"]
    BUS -->|"Prompt + --ui-mode / --web-model gates"| WEB["Gemini Web (English UI / Developer Mode / Native Allow-Deny)"]
    WEB -->|"HTTPS Streamable HTTP POST /mcp/<256-bit-key>"| TUN["HTTPS Tunnel (ngrok / Cloudflare Tunnel)"]
    TUN -->|"127.0.0.1:3006 (loopback only)"| GW["geminix Gateway (SandboxPath / AppPaths / WorkspaceLedger)"]
    GW -->|"report_task_done -> <=3 KiB JSON + exit 0-7, 10-15"| AG
```

**Safe-by-Default opt-in switches** (default exposes **9 tools** locked to `--root`; disabled tools are hidden and direct calls return JSON-RPC `-32601`; `/health` reports `version`, `tools`, `shell_exec`, `delegate`, `read_image`, `extra_read_roots_count`, `redaction`, `isolation_lease`, `fs_mode`, `unrestricted_fs`; `geminix browser start` launches a detached Linux Chromium instance with loopback CDP and profile lock checks; `geminix doctor` verifies `/health`, delegate mode, and Chrome CDP readiness):
- `--enable-shell-exec` (`allow_shell_exec = true`): exposes `shell_exec` (unrestricted OS shell, no rollback).
- `--enable-delegate` (`enable_delegate = true`): exposes local task bus + `get_pending_task` & `report_task_done` (`11` tools; `12` with shell; `13` with both shell and `read_image`).
- `--enable-read-image` (`allow_read_image = true`): exposes the read-only `read_image` MCP tool (PNG/JPEG/WebP/GIF `ImageContent`). Kept opt-in because Gemini Web Developer Mode's cloud MCP bridge currently strips `ImageContent` blocks from MCP tool responses; use `geminix delegate --attach <FILE>` to send local images into Gemini Web's native vision pipeline, or enable `read_image` for MCP clients that render `ImageContent` directly.
- `--read-root <DIR|alias=DIR>` (`[gateway] extra_read_roots` in `config.toml`): repeatable external read-only directory allowlist for `workspace_snapshot`, `code_outline`, `code_search`, `batch_read`, `read_image`, and `delegate --attach` (`@alias/rel/path` display, never writable and never allowed as `shell_exec` / `acceptance_cwd`; startup rejects `/`, drive/UNC roots, `$HOME` unless `--allow-broad-read-root`, and any gateway control path).
- `--unrestricted-fs` (`[gateway] allow_unrestricted_fs = true`): allows absolute/cross-directory paths across the 9 native tools and `shell_exec` (including cross-directory snapshots/rollback) while keeping `config.toml` and `secret.key` hard-blocked.

## Built-in Tools (9 Default, up to 13 Opt-in)

| Tool | Annotation | Purpose & Guardrails |
|---|---|---|
| `workspace_snapshot` | `readOnlyHint: true` | `.gitignore`-aware tree (`depth=3`, `max_entries=500`), scoped `git status --short` / `git diff --stat`, and reserved `WorkspaceLedger` tail. Optional `include_preflight` adds Git, project manifest, and CI checks. |
| `code_outline` | `readOnlyHint: true` | `.rs` via `syn` AST (with syntax fallback) and `.ts/.tsx` via a pure-Rust lexical scanner. Reports 1-based start and end line ranges (`Lstart-Lend`) for declarations. The TS scanner covers top-level `interface/type/enum/class/function`, exported functions/components, and class methods, and skips bodies, `.d.ts`, `dist/`, and `node_modules/`. |
| `code_search` | `readOnlyHint: true` | Embedded `grep-searcher` + `ignore`; skips binaries & `target/`; supports regex, `glob`, `subpath`, `context` (default `2`), `max_hits` (default `60`). |
| `batch_read` | `readOnlyHint: true` | Up to `8` file ranges (`1`-based inclusive `L{n}:` lines + total lines) with a `sha256:<16hex>` header computed from the original bytes. Redacts text before slicing and truncates at complete lines with JSON continuation ranges (default `96 KiB` cap). |
| `git_diff` | `readOnlyHint: true` | Literal workspace `paths` with optional `staged`, `base_ref`, `context_lines`, `subpath`, and `max_bytes` (default `96 KiB`). Disables external diff/textconv, reports truncation file/hunk and untracked files, and adds `[SYMBOL SUMMARY]` for supported symbol changes. |
| `safe_patch` | `destructiveHint: true` | Two-phase atomic multi-file patch. Edits require an exact `old_str` count (`expect` defaults to `1`). Creates require `create: true`, empty `old_str`, omitted `expect`, and a new path. Optional `expected_sha256` enforces compare-and-swap (CAS) against the original bytes. The `allowed_write_globs` and `forbidden_paths` write fence applies to each edit, and edits that introduce redaction placeholders are rejected. Snapshots under `$XDG_STATE_HOME/geminix/workspaces/<hash>/snapshots/` precede atomic rename or `persist_noclobber` with failure compensation. Returns a `similar` unified diff. Optional `verify` runs a `read_only = true` preset in the same turn. |
| `file_ops` | `destructiveHint: true` | Batch path-checked filesystem operations (`mkdir`, `move`, `copy`; up to `100` ops per call) for files (including binary assets such as images) and directories within or across registered workspaces (`from_workspace` / `to_workspace`). Performs full-batch preflight validation (with optional `dry_run: true`), enforces `SandboxPath`, `WriteFence`, reserved-dir blocks (`.git`/`target`/`node_modules`), sensitive-file read blocks, and symlink rejection. `overwrite` defaults to `false` and only allows file-to-file replacement (never overwrites directories). Copy budget capped at `256` files / `128 MiB` per call. Recorded in `WorkspaceLedger` (`recent_file_ops`); not undone by `rollback_last`. |
| `scoped_exec` | `destructiveHint: true` | Direct `Command::new` execution of a `config.toml` `[presets.*]` entry (no shell, metacharacters blocked, configurable `[limits] max_timeout_ms` defaulting to `18s` up to `300s`, `kill_on_drop`, output capped at first `4 KiB` + last `12 KiB`). |
| `rollback_last` | `destructiveHint: true` | Atomically restores modified files' contents and permissions and deletes files created by the latest or specified `snapshot_id` from `$XDG_STATE_HOME/geminix/workspaces/<hash>/snapshots/` (supports cross-directory rollback in unrestricted mode with protected-path checks). |
| `shell_exec` | `destructiveHint: true` | **Opt-in (`--enable-shell-exec`).** Unrestricted `sh` shell access; `subpath`, `60s` default / `300s` max timeout, UTF-8, process-group kill, head/tail capture, JSON output; logged locally, no OS sandbox/rollback. |
| `read_image` | `readOnlyHint: true` | **Opt-in (`--enable-read-image`).** Reads PNG/JPEG/WebP/GIF inside `--root` or `extra_read_roots` (`@alias/rel/path`) with TOCTOU-safe bounded streaming (default `2 MiB`, cap `8 MiB`, bypasses `96 KiB` text cap), pure-Rust magic-byte & dimension parsing (rejects SVG/HTML/HEIC/BMP/text), sensitive-filename blocklist, returning `[text metadata, ImageContent]`. Note: Gemini Web currently strips MCP `ImageContent`; use `delegate --attach` for Gemini Web vision. |
| `get_pending_task` | `readOnlyHint: true`, `idempotentHint: true` | **Opt-in (`--enable-delegate`).** Fetches active pending delegated task payload, constraints, and up to 24 KiB of anchored `context_files` (`path`, `path:start-end`, or `path#symbol` with `sha256_prefix`) from the local task bus (zero approval cards). |
| `report_task_done` | `idempotentHint: true` | **Opt-in (`--enable-delegate`).** Submits structured summary, changed files, verification, blockers/questions, waking `geminix delegate` immediately. Deduplicates server-side acceptance runs by `acceptance_attempt` (default `1`, returning `next_acceptance_attempt` after failures). |

## Configuration & Tool Specs (`config.toml`)

Loaded from global `--config <path>` (defaults to `$XDG_CONFIG_HOME/geminix/config.toml`, auto-initialized on first gateway run). Precedence across gateway and subcommands is always **`CLI flags > environment variables > config.toml > built-in defaults`**. Size values use `bytesize` and accept human-readable units (`"96 KiB"`, `"128 MiB"`, `"1 GiB"`) or raw byte integers. Startup **fails closed** on unknown fields or if `--config` resolves inside any sandboxed `--root`.

```toml
[gateway]
host = "127.0.0.1"
port = 3006
# workspaces = ["app=/path/to/app", "docs=/path/to/docs"] # used when --root is omitted
allow_shell_exec = false      # default off; or --enable-shell-exec
enable_delegate = false       # default off; or --enable-delegate
allow_unrestricted_fs = false # default off; or --unrestricted-fs
allow_read_image = false      # default off; or --enable-read-image
extra_read_roots = []         # array or [gateway.extra_read_roots] alias = "DIR" table
allowed_write_globs = []
forbidden_paths = []

[limits]
max_timeout_ms = 18000          # scoped_exec timeout ceiling (1..=300000 ms)
max_response_size = "96 KiB"    # read-only tool response cap (up to 16 MiB)
max_file_size = "8 MiB"         # single text file cap for batch_read/code_search/safe_patch
max_image_size = "8 MiB"        # read_image max_bytes ceiling (up to 64 MiB)
shell_timeout_ms = 60000        # shell_exec default timeout (up to 300000 ms)
shell_max_output_size = "64 KiB" # shell_exec per-stream retained cap
snapshot_retention = 20         # rollback_last snapshots kept per workspace (1..=500)

[file_ops]
max_ops = 100                   # max operations per file_ops call (1..=10000)
max_copy_files = 256            # max copied files per call (walk cap scales automatically)
max_copy_size = "128 MiB"       # max copied bytes per call (up to 64 GiB)

[redaction]
enabled = true
block_sensitive_files = true

[browser]
# cdp_port = 9222
# binary = "chromium"
# profile_dir = "/path/to/chrome-profile"
# url = "https://gemini.google.com/app"
# wait_timeout_sec = 15

[delegate]
# cdp_port = 9222               # falls back to browser.cdp_port when omitted
# mention = "geminix"
# ui_mode = "task"
# web_model = ["Helium"]
# no_notify = false
# ready_timeout_sec = 60
# attach_timeout_sec = 30
# connecting_stall_sec = 45
```

Shipped [`config.toml`](../config.toml) includes only non-mutating presets: `cargo_check` (`read_only = true`, `cargo check --message-format=short`, no extra args, valid `verify`), `cargo_test` (`cargo test`, extra args `^[a-zA-Z0-9_:\-]+$`, not a `verify` target), and `git_readonly` (`read_only = true`, `status/diff/log/branch` with `--no-ext-diff --no-textconv`, valid `verify`). Reference snippets for Python, Node/TS, Go, and opt-in writable presets (`cargo_any`, `git_any` — 19 local subcommands, never snapshotted or valid `verify`) live in [`examples/presets.example.toml`](../examples/presets.example.toml) for copying into `~/.config/geminix/config.toml`. Shell executables (`cmd`, `powershell`, `pwsh`, `sh`, `bash`, `.bat`, `.ps1`, `.sh`) and metacharacters are rejected in `scoped_exec` presets only (not `shell_exec`).

- **`batch_read` continuation**: respects independent entry/hit/`8 MiB` file limits; ends truncated output with `[BATCH_READ_TRUNCATION]` + JSON `{"truncated":true,"max_bytes":98304,"resume":[{"path":...,"last_output_line":420,"remaining_start_line":421,"remaining_end_line":900,"total_lines":900}]}` (`last_output_line=null` if not started; oversized single line or insufficient metadata budget returns an explicit error).
- **`shell_exec`**: `{"command":"cargo test --workspace","subpath":"backend","shell":"sh","timeout_ms":120000}`. `subpath` defaults to `.` (rejects `..` & symlink escape); `timeout_ms` defaults to `60000`, caps at `300000`, rejects `0` (guard adds `5s` cleanup grace vs `20s` for ordinary tools). Only `sh` is supported. Each stream retains first `8 KiB` + last `56 KiB` (`64 KiB` raw + omission marker) on valid UTF-8 boundaries; Unix process groups terminate the whole tree and bound pipe draining. Last `10` records are stored in `$XDG_STATE_HOME/geminix/workspaces/<hash>/state.json` (`recent_commands`) and invalidate prior checks — **do not put secrets in commands**.
- **`git_diff`**: `{"paths":["src/main.rs"],"staged":false,"base_ref":"HEAD","context_lines":3,"max_bytes":98304}`. Empty/omitted `paths` diffs the whole workspace (supports deleted tracked files); `context_lines` max `1000`; `max_bytes` range `1024..16777216`; disables external diff/textconv/color/renames and excludes generated/internal dirs; `[GIT_DIFF_TRUNCATION]` JSON reports file, last line/hunk, and remaining bytes.
- **TypeScript outline** uses a pure-Rust lexical scanner (no tree-sitter/C dependency) that skips comments, strings, templates, regexes, and JSX. It emits `file: Lstart-Lend signature | ...` with ranges starting at the declaration keyword or class method name, and uses `Lstart` for single-line declarations. It skips namespaces, interface members, destructured bindings, and arbitrary HOC aliases. Regex/JSX disambiguation is heuristic, and template/JSX nesting is capped at `64`.

## Compliance & Security Guardrails

GemiNix is **not** a private-API wrapper (`batchexecute`), cookie/token harvester (`SNlM0e` / OAuth), multi-account proxy pool, or DOM-injecting browser extension:

| Dimension | GemiNix Design |
|---|---|
| **Protocol Layer** | **Core MCP Gateway**: 100% official Streamable HTTP MCP (`rmcp` + native `readOnlyHint`/`destructiveHint` + Allow/Deny cards). **Optional `delegate` layer**: loopback-only Chrome CDP (`127.0.0.1`/`localhost`) for prompt input/polling — all tool calls still run over official MCP. |
| **Credentials & Concurrency** | **Zero credential touch** (never reads cookies/tokens/passwords); single personal signed-in Chrome profile; local task bus enforces one active task at a time (`409 Conflict` on overlap). |
| **Human-in-the-Loop Red Lines** | GemiNix uses the signed-in browser and leaves sign-in, CAPTCHA, and Allow/Deny actions to the user. Sign-in or CAPTCHA blocks and approval timeouts return code `4` (`needs_human`). Model rate limits return code `15` (`rate_limited`). |
| **Data Path** | Pure local binary, zero third-party relay or telemetry; direct traffic over your own HTTPS tunnel. |

1. **Mode Boundary & ToS Note**: Mode 1 (Local Coding Agent) uses **zero CDP / zero browser automation** and follows [Google's Custom Connected Apps docs](https://support.google.com/gemini/answer/17209137). Mode 2 adds local real-browser input assistance on top of official MCP; platform policies remain governed by Google's Terms of Service — use strictly with your own personal account for normal development.
2. **Sandbox & Auth**: mandatory `--root` by default (`fs::canonicalize`, parent-traversal & symlink escape rejection; excludes `.git/`, `target/`, `node_modules/`); constant-time 43-char URL-safe base64 `256-bit` key check (`/mcp/<key>`, `404` on unknown routes/keys, `16 MiB` `/mcp` body cap returning `413`).
3. **Local Control Plane Isolation**: refuses non-loopback `--host`; `/health`, `POST /abort`, and `/local/*` verify `ConnectInfo` loopback IP and local `Host`, returning `403` on any `CF-Connecting-IP`, `X-Forwarded-For`, `X-Forwarded-Host`, `X-Real-IP`, `True-Client-IP`, `Via`, `Forwarded`, or `Origin` header. If using a header-stripping reverse proxy, expose only `/mcp/*`.
4. **Trust Boundary & Control-File Protection**: `read_only = true` in `config.toml` is an operator flag, not an OS container (`cargo check` can run `build.rs` — only point `--root` at trusted repos). Startup rejects `--config` inside `--root` (keep any custom config outside the project you target); `config.toml`, `secret.key`, and all XDG `config_dir` / `data_dir` / `state_dir` / `runtime_dir` paths stay hard-blocked even under `--unrestricted-fs`.
5. **Sentinel Hardening**: `delegate` defaults to trusting only `report_task_done` MCP receipts (`GEMINIX_DONE:` text lines are ignored unless `--allow-text-sentinel` is explicitly passed with matching `task_id` and no `--acceptance` commands configured).

## v0.6.0 tool contracts

- Set `include_preflight` on `workspace_snapshot` to include Git status, Cargo and Node lockfiles, Python and Go manifests, and CI workflow events. Each check reports its own warning. Checks can run locally without a shell. For release validation, use `tracejit-gate release --workspace <root>` with a clean checkout.
- `code_outline` includes ranges such as `L12-L30`. The symbol summary in `git_diff` uses `+`, `-`, `~`, and `!` for additions, removals, internal or private changes, and public API changes. `! -` marks a removed public symbol. Summaries cover up to 20 Rust/TS/TSX files, 256 KiB per version of a file, and three seconds. Untracked files still require `workspace_snapshot` and `batch_read`.
- `batch_read` includes a `sha256:<16hex>` prefix computed from the original file bytes. Pass the prefix or a full SHA-256 as `expected_sha256` on each `safe_patch` edit. Every edit in a batch compares against the file before the batch. New files use `create: true` with an omitted hash.
- `allowed_write_globs` and `forbidden_paths` constrain `safe_patch`. The global and active task scopes must both allow a write. A forbidden match takes precedence. `*` matches within a path component. Use `**` for descendants. `scoped_exec`, `shell_exec`, and acceptance commands execute with the gateway user's OS permissions.
- Default text redaction covers known credential patterns and the gateway key. JSON tools add `redacted_secrets` when matches are detected. Text tools return a separate notice. `[redaction].extra_patterns` adds regex rules and `[redaction].allow_paths` exempts fixture paths from sensitive filename checks. `--no-redact` disables pattern filtering for the invocation. The gateway key still receives literal filtering. Rollback snapshots preserve source bytes for exact restoration. Image pixels and native attachments are sent without content redaction.
