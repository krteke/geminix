# Examples & Templates

The repository root [`config.toml`](../config.toml) is the **ready-to-use default** global config (auto-initialized to `~/.config/geminix/config.toml` on first gateway run, with non-mutating Rust/Git presets: `cargo_check`, `cargo_test`, `git_readonly`, and `allow_shell_exec = false`, `enable_delegate = false`).

The files in this directory are reference templates and are **not** loaded automatically:

| File | Purpose | How to Use |
|---|---|---|
| [`presets.example.toml`](presets.example.toml) | Reference `[presets.*]` snippets for Python, Node.js/TS, Go, and opt-in writable Rust/Git (`cargo_any`, `git_any`) | Copy any `[presets.*]` sections you need into `~/.config/geminix/config.toml` |
| [`delegation-rule.md`](delegation-rule.md) | Host-agent delegation rule (中文) | Global/project rule for Antigravity, Claude Code, or Cursor (or install via `geminix install-rule`) |
| [`delegation-rule.en.md`](delegation-rule.en.md) | Host-agent delegation rule (English) | English equivalent of `delegation-rule.md` |
