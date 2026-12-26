//! Unified GemiNix configuration (`~/.config/geminix/config.toml`).
//!
//! Precedence across CLI subcommands and the gateway is always:
//! `CLI flags > environment variables > config.toml > built-in defaults`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bytesize::ByteSize;
use serde::Deserialize;
use serde::de::{MapAccess, SeqAccess, Visitor};
use thiserror::Error;

use crate::browser::{DEFAULT_BROWSER_URL, DEFAULT_CDP_PORT, DEFAULT_WAIT_TIMEOUT_SEC};
use crate::local_http::validate_loopback_host;
use crate::paths::AppPaths;
use crate::redact::RedactionConfig;
use crate::sandbox::ReadRootSpec;
use crate::workspace::WorkspaceSpec;

pub const DEFAULT_GATEWAY_HOST: &str = "127.0.0.1";
pub const DEFAULT_GATEWAY_PORT: u16 = 3006;

pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 18_000;
pub const MAX_EXEC_TIMEOUT_MS: u64 = 300_000;

pub const DEFAULT_RESPONSE_BYTES: usize = 96 * 1024;
pub const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

pub const DEFAULT_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_CONFIGURED_FILE_BYTES: u64 = 512 * 1024 * 1024;

pub const DEFAULT_IMAGE_LIMIT_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_IMAGE_REQUEST_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CONFIGURED_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

pub const DEFAULT_SHELL_TIMEOUT_MS: u64 = 60_000;
pub const MAX_SHELL_TIMEOUT_MS: u64 = 300_000;

pub const DEFAULT_SHELL_OUTPUT_BYTES: usize = 64 * 1024;
pub const MIN_SHELL_OUTPUT_BYTES: u64 = 1024;
pub const MAX_CONFIGURED_SHELL_OUTPUT_BYTES: u64 = 16 * 1024 * 1024;

pub const DEFAULT_SNAPSHOT_RETENTION: usize = 20;
pub const MAX_SNAPSHOT_RETENTION: usize = 500;

pub const DEFAULT_FILE_OPS_MAX_OPS: usize = 100;
pub const MAX_CONFIGURED_FILE_OPS: usize = 10_000;

pub const DEFAULT_FILE_OPS_MAX_COPY_FILES: usize = 256;
pub const MAX_CONFIGURED_COPY_FILES: usize = 100_000;

pub const DEFAULT_FILE_OPS_MAX_COPY_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_CONFIGURED_COPY_BYTES: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("failed to parse config.toml: {0}")]
    Parse(String),
    #[error("invalid config.toml: {0}")]
    Invalid(String),
    #[error(
        "config file {0} is inside --root; the model could edit it, so keep it outside the exposed workspace"
    )]
    InsideRoot(String),
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    #[serde(default)]
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub file_ops: FileOpsConfig,
    #[serde(default)]
    pub redaction: RedactionConfig,
    #[serde(default)]
    pub browser: BrowserConfig,
    #[serde(default)]
    pub delegate: DelegateConfig,
    #[serde(default)]
    pub presets: BTreeMap<String, PresetConfig>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Optional default registered workspaces (`DIR` or `alias=DIR`).
    /// Overridden when `--root` is passed on the command line.
    #[serde(default)]
    pub workspaces: Vec<String>,
    /// Safe-by-default: unrestricted shell execution stays off unless an
    /// operator explicitly opts in here or via `--enable-shell-exec`.
    #[serde(default)]
    pub allow_shell_exec: bool,
    /// Opt-in delegation task bus tools (`get_pending_task`, `report_task_done`).
    #[serde(default)]
    pub enable_delegate: bool,
    /// Opt-in unrestricted filesystem mode (cross-directory/absolute access).
    #[serde(default)]
    pub allow_unrestricted_fs: bool,
    /// Opt-in `read_image` MCP tool for inspecting PNG/JPEG/WebP/GIF images.
    #[serde(default)]
    pub allow_read_image: bool,
    /// Optional extra read-only directories for read tools (array or table mapping aliases to paths).
    #[serde(default, deserialize_with = "deserialize_extra_read_roots")]
    pub extra_read_roots: Vec<ReadRootSpec>,
    /// Code-level write fence for `safe_patch` and `file_ops`. Empty means every workspace path is writable.
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            workspaces: Vec::new(),
            allow_shell_exec: false,
            enable_delegate: false,
            allow_unrestricted_fs: false,
            allow_read_image: false,
            extra_read_roots: Vec::new(),
            allowed_write_globs: Vec::new(),
            forbidden_paths: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    #[serde(default = "default_max_timeout_ms")]
    pub max_timeout_ms: u64,
    #[serde(default = "default_max_response_size")]
    pub max_response_size: ByteSize,
    #[serde(default = "default_max_file_size")]
    pub max_file_size: ByteSize,
    #[serde(default = "default_max_image_size")]
    pub max_image_size: ByteSize,
    #[serde(default = "default_shell_timeout_ms")]
    pub shell_timeout_ms: u64,
    #[serde(default = "default_shell_max_output_size")]
    pub shell_max_output_size: ByteSize,
    #[serde(default = "default_snapshot_retention")]
    pub snapshot_retention: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_timeout_ms: default_max_timeout_ms(),
            max_response_size: default_max_response_size(),
            max_file_size: default_max_file_size(),
            max_image_size: default_max_image_size(),
            shell_timeout_ms: default_shell_timeout_ms(),
            shell_max_output_size: default_shell_max_output_size(),
            snapshot_retention: default_snapshot_retention(),
        }
    }
}

impl LimitsConfig {
    #[must_use]
    pub fn max_response_bytes(&self) -> usize {
        self.max_response_size.as_u64() as usize
    }

    #[must_use]
    pub fn max_file_bytes(&self) -> u64 {
        self.max_file_size.as_u64()
    }

    #[must_use]
    pub fn max_image_bytes(&self) -> usize {
        self.max_image_size.as_u64() as usize
    }

    #[must_use]
    pub fn default_image_bytes(&self) -> usize {
        DEFAULT_IMAGE_REQUEST_BYTES.min(self.max_image_bytes())
    }

    #[must_use]
    pub fn shell_max_output_bytes(&self) -> usize {
        self.shell_max_output_size.as_u64() as usize
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FileOpsConfig {
    #[serde(default = "default_file_ops_max_ops")]
    pub max_ops: usize,
    #[serde(default = "default_file_ops_max_copy_files")]
    pub max_copy_files: usize,
    #[serde(default = "default_file_ops_max_copy_size")]
    pub max_copy_size: ByteSize,
}

impl Default for FileOpsConfig {
    fn default() -> Self {
        Self {
            max_ops: default_file_ops_max_ops(),
            max_copy_files: default_file_ops_max_copy_files(),
            max_copy_size: default_file_ops_max_copy_size(),
        }
    }
}

impl FileOpsConfig {
    #[must_use]
    pub fn max_copy_bytes(&self) -> u64 {
        self.max_copy_size.as_u64()
    }

    /// Derived directory walk cap so raising `max_copy_files` never collides with a hidden walk ceiling.
    #[must_use]
    pub fn max_walk_entries(&self) -> usize {
        self.max_copy_files.saturating_mul(8).max(2048)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BrowserConfig {
    #[serde(default)]
    pub cdp_port: Option<u16>,
    #[serde(default)]
    pub binary: Option<PathBuf>,
    #[serde(default)]
    pub profile_dir: Option<PathBuf>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub wait_timeout_sec: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DelegateConfig {
    #[serde(default)]
    pub cdp_port: Option<u16>,
    #[serde(default)]
    pub mention: Option<String>,
    #[serde(default)]
    pub ui_mode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub web_model: Vec<String>,
    #[serde(default)]
    pub no_notify: Option<bool>,
    #[serde(default)]
    pub ready_timeout_sec: Option<u64>,
    #[serde(default)]
    pub attach_timeout_sec: Option<u64>,
    #[serde(default)]
    pub connecting_stall_sec: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PresetConfig {
    pub program: String,
    #[serde(default)]
    pub fixed_args: Vec<String>,
    /// Appended after fixed_args only when the caller supplies no arguments.
    #[serde(default)]
    pub default_args: Vec<String>,
    pub allow_extra_args: Option<bool>,
    #[serde(default)]
    pub allowed_subcommands: Vec<String>,
    pub allowed_arg_pattern: Option<String>,
    /// Operator assertion, not an OS-level sandbox. E.g. cargo check runs build.rs.
    #[serde(default)]
    pub read_only: bool,
}

impl AppConfig {
    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        let config: Self =
            toml::from_str(source).map_err(|error| ConfigError::Parse(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let source = fs::read_to_string(path)?;
        Self::parse(&source)
    }

    /// Load an explicit `--config` path if provided, otherwise load `paths.config_file()` if it
    /// already exists, or return built-in defaults without creating files on disk.
    pub fn load_optional(path: Option<&Path>, paths: &AppPaths) -> Result<Self, ConfigError> {
        if let Some(explicit) = path {
            return Self::load(explicit);
        }
        let default_path = paths.config_file();
        if default_path.exists() {
            Self::load(&default_path)
        } else {
            Ok(Self::default())
        }
    }

    /// Reject a config file that lives inside a sandboxed workspace: `safe_patch`
    /// could otherwise rewrite it and grant itself new capabilities.
    pub fn ensure_outside_root(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
    ) -> Result<(), ConfigError> {
        let root = fs::canonicalize(root)?;
        let config = fs::canonicalize(config_path)?;
        if config.starts_with(&root) {
            return Err(ConfigError::InsideRoot(config.display().to_string()));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_loopback_host(&self.gateway.host).map_err(|_| {
            ConfigError::Invalid("gateway.host must be 127.0.0.1, ::1, or localhost".into())
        })?;
        for raw in &self.gateway.workspaces {
            WorkspaceSpec::parse(raw)
                .map_err(|err| ConfigError::Invalid(format!("gateway.workspaces: {err}")))?;
        }

        if self.limits.max_timeout_ms == 0 || self.limits.max_timeout_ms > MAX_EXEC_TIMEOUT_MS {
            return Err(ConfigError::Invalid(format!(
                "limits.max_timeout_ms must be between 1 and {MAX_EXEC_TIMEOUT_MS}"
            )));
        }
        let resp_bytes = self.limits.max_response_size.as_u64();
        if resp_bytes == 0 || resp_bytes > MAX_RESPONSE_BYTES {
            return Err(ConfigError::Invalid(format!(
                "limits.max_response_size must be between 1 B and {} ({MAX_RESPONSE_BYTES} bytes)",
                ByteSize::b(MAX_RESPONSE_BYTES)
            )));
        }
        let file_bytes = self.limits.max_file_size.as_u64();
        if file_bytes == 0 || file_bytes > MAX_CONFIGURED_FILE_BYTES {
            return Err(ConfigError::Invalid(format!(
                "limits.max_file_size must be between 1 B and {} ({MAX_CONFIGURED_FILE_BYTES} bytes)",
                ByteSize::b(MAX_CONFIGURED_FILE_BYTES)
            )));
        }
        let image_bytes = self.limits.max_image_size.as_u64();
        if image_bytes == 0 || image_bytes > MAX_CONFIGURED_IMAGE_BYTES {
            return Err(ConfigError::Invalid(format!(
                "limits.max_image_size must be between 1 B and {} ({MAX_CONFIGURED_IMAGE_BYTES} bytes)",
                ByteSize::b(MAX_CONFIGURED_IMAGE_BYTES)
            )));
        }
        if self.limits.shell_timeout_ms == 0 || self.limits.shell_timeout_ms > MAX_SHELL_TIMEOUT_MS
        {
            return Err(ConfigError::Invalid(format!(
                "limits.shell_timeout_ms must be between 1 and {MAX_SHELL_TIMEOUT_MS}"
            )));
        }
        let shell_out = self.limits.shell_max_output_size.as_u64();
        if !(MIN_SHELL_OUTPUT_BYTES..=MAX_CONFIGURED_SHELL_OUTPUT_BYTES).contains(&shell_out) {
            return Err(ConfigError::Invalid(format!(
                "limits.shell_max_output_size must be between 1 KiB and {}",
                ByteSize::b(MAX_CONFIGURED_SHELL_OUTPUT_BYTES)
            )));
        }
        if self.limits.snapshot_retention == 0
            || self.limits.snapshot_retention > MAX_SNAPSHOT_RETENTION
        {
            return Err(ConfigError::Invalid(format!(
                "limits.snapshot_retention must be between 1 and {MAX_SNAPSHOT_RETENTION}"
            )));
        }

        if self.file_ops.max_ops == 0 || self.file_ops.max_ops > MAX_CONFIGURED_FILE_OPS {
            return Err(ConfigError::Invalid(format!(
                "file_ops.max_ops must be between 1 and {MAX_CONFIGURED_FILE_OPS}"
            )));
        }
        if self.file_ops.max_copy_files == 0
            || self.file_ops.max_copy_files > MAX_CONFIGURED_COPY_FILES
        {
            return Err(ConfigError::Invalid(format!(
                "file_ops.max_copy_files must be between 1 and {MAX_CONFIGURED_COPY_FILES}"
            )));
        }
        let copy_bytes = self.file_ops.max_copy_size.as_u64();
        if copy_bytes == 0 || copy_bytes > MAX_CONFIGURED_COPY_BYTES {
            return Err(ConfigError::Invalid(format!(
                "file_ops.max_copy_size must be between 1 B and {}",
                ByteSize::b(MAX_CONFIGURED_COPY_BYTES)
            )));
        }

        if self.browser.cdp_port == Some(0) {
            return Err(ConfigError::Invalid(
                "browser.cdp_port must be between 1 and 65535".into(),
            ));
        }
        if let Some(url) = &self.browser.url
            && url.trim().is_empty()
        {
            return Err(ConfigError::Invalid("browser.url cannot be empty".into()));
        }
        if let Some(wait) = self.browser.wait_timeout_sec
            && !(1..=300).contains(&wait)
        {
            return Err(ConfigError::Invalid(
                "browser.wait_timeout_sec must be between 1 and 300".into(),
            ));
        }

        if self.delegate.cdp_port == Some(0) {
            return Err(ConfigError::Invalid(
                "delegate.cdp_port must be between 1 and 65535".into(),
            ));
        }
        if let Some(sec) = self.delegate.ready_timeout_sec
            && !(1..=600).contains(&sec)
        {
            return Err(ConfigError::Invalid(
                "delegate.ready_timeout_sec must be between 1 and 600".into(),
            ));
        }
        if let Some(sec) = self.delegate.attach_timeout_sec
            && !(1..=120).contains(&sec)
        {
            return Err(ConfigError::Invalid(
                "delegate.attach_timeout_sec must be between 1 and 120".into(),
            ));
        }
        if let Some(sec) = self.delegate.connecting_stall_sec
            && sec > 600
        {
            return Err(ConfigError::Invalid(
                "delegate.connecting_stall_sec must be between 0 and 600".into(),
            ));
        }

        Ok(())
    }

    #[must_use]
    pub fn effective_port(&self, cli_port: Option<u16>) -> u16 {
        cli_port.unwrap_or(self.gateway.port)
    }

    #[must_use]
    pub fn effective_host<'a>(&'a self, cli_host: Option<&'a str>) -> &'a str {
        cli_host.unwrap_or(&self.gateway.host)
    }

    #[must_use]
    pub fn effective_browser_cdp_port(&self, cli_cdp_port: Option<u16>) -> u16 {
        cli_cdp_port
            .or(self.browser.cdp_port)
            .unwrap_or(DEFAULT_CDP_PORT)
    }

    #[must_use]
    pub fn effective_delegate_cdp_port(&self, cli_cdp_port: Option<u16>) -> u16 {
        cli_cdp_port
            .or(self.delegate.cdp_port)
            .or(self.browser.cdp_port)
            .unwrap_or(DEFAULT_CDP_PORT)
    }

    #[must_use]
    pub fn effective_browser_url(&self, cli_url: Option<String>) -> String {
        cli_url
            .or_else(|| self.browser.url.clone())
            .unwrap_or_else(|| DEFAULT_BROWSER_URL.to_owned())
    }

    #[must_use]
    pub fn effective_browser_wait_timeout_sec(&self, cli_wait: Option<u64>) -> u64 {
        cli_wait
            .or(self.browser.wait_timeout_sec)
            .unwrap_or(DEFAULT_WAIT_TIMEOUT_SEC)
    }

    #[must_use]
    pub fn effective_browser_binary(&self, cli_browser: Option<PathBuf>) -> Option<PathBuf> {
        cli_browser.or_else(|| {
            std::env::var_os("GEMINIX_BROWSER")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| self.browser.binary.clone())
        })
    }

    #[must_use]
    pub fn effective_browser_profile_dir(&self, cli_profile: Option<PathBuf>) -> Option<PathBuf> {
        cli_profile.or_else(|| self.browser.profile_dir.clone())
    }

    #[must_use]
    pub fn effective_mention(&self, cli_mention: Option<String>) -> Option<String> {
        cli_mention
            .or_else(|| std::env::var("GEMINIX_MENTION").ok())
            .or_else(|| self.delegate.mention.clone())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    #[must_use]
    pub fn effective_ui_mode(&self, cli_ui_mode: Option<String>) -> Option<String> {
        cli_ui_mode
            .or_else(|| std::env::var("GEMINIX_UI_MODE").ok())
            .or_else(|| self.delegate.ui_mode.clone())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    #[must_use]
    pub fn effective_web_models(&self, cli_models: &[String]) -> Vec<String> {
        if !cli_models.is_empty() {
            return cli_models.to_vec();
        }
        if let Ok(env_val) = std::env::var("GEMINIX_WEB_MODEL")
            && !env_val.trim().is_empty()
        {
            return vec![env_val];
        }
        self.delegate.web_model.clone()
    }

    #[must_use]
    pub fn effective_no_notify(&self) -> bool {
        if let Ok(raw) = std::env::var("GEMINIX_NO_NOTIFY")
            && !raw.trim().is_empty()
        {
            return raw == "1" || raw.eq_ignore_ascii_case("true");
        }
        self.delegate.no_notify.unwrap_or(false)
    }

    #[must_use]
    pub fn effective_ready_timeout_sec(&self) -> Option<u64> {
        if let Ok(raw) = std::env::var("GEMINIX_READY_TIMEOUT_SEC")
            && let Ok(parsed) = raw.trim().parse::<u64>()
        {
            return Some(parsed.clamp(1, 600));
        }
        self.delegate.ready_timeout_sec
    }

    #[must_use]
    pub fn effective_attach_timeout_sec(&self) -> Option<u64> {
        if let Ok(raw) = std::env::var("GEMINIX_ATTACH_TIMEOUT_SEC")
            && let Ok(parsed) = raw.trim().parse::<u64>()
        {
            return Some(parsed.clamp(1, 120));
        }
        self.delegate.attach_timeout_sec
    }

    #[must_use]
    pub fn effective_connecting_stall_sec(&self) -> Option<u64> {
        if let Ok(raw) = std::env::var("GEMINIX_CONNECTING_STALL_SEC")
            && let Ok(parsed) = raw.trim().parse::<u64>()
        {
            return Some(parsed);
        }
        self.delegate.connecting_stall_sec
    }
}

fn default_host() -> String {
    DEFAULT_GATEWAY_HOST.to_owned()
}

fn default_port() -> u16 {
    DEFAULT_GATEWAY_PORT
}

fn default_max_timeout_ms() -> u64 {
    DEFAULT_EXEC_TIMEOUT_MS
}

fn default_max_response_size() -> ByteSize {
    ByteSize::b(DEFAULT_RESPONSE_BYTES as u64)
}

fn default_max_file_size() -> ByteSize {
    ByteSize::b(DEFAULT_FILE_BYTES)
}

fn default_max_image_size() -> ByteSize {
    ByteSize::b(DEFAULT_IMAGE_LIMIT_BYTES as u64)
}

fn default_shell_timeout_ms() -> u64 {
    DEFAULT_SHELL_TIMEOUT_MS
}

fn default_shell_max_output_size() -> ByteSize {
    ByteSize::b(DEFAULT_SHELL_OUTPUT_BYTES as u64)
}

fn default_snapshot_retention() -> usize {
    DEFAULT_SNAPSHOT_RETENTION
}

fn default_file_ops_max_ops() -> usize {
    DEFAULT_FILE_OPS_MAX_OPS
}

fn default_file_ops_max_copy_files() -> usize {
    DEFAULT_FILE_OPS_MAX_COPY_FILES
}

fn default_file_ops_max_copy_size() -> ByteSize {
    ByteSize::b(DEFAULT_FILE_OPS_MAX_COPY_BYTES)
}

fn deserialize_extra_read_roots<'de, D>(deserializer: D) -> Result<Vec<ReadRootSpec>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ExtraReadRootsVisitor;

    impl<'de> Visitor<'de> for ExtraReadRootsVisitor {
        type Value = Vec<ReadRootSpec>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an array of directory paths or a table mapping aliases to paths")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut roots = Vec::new();
            while let Some(path) = seq.next_element::<String>()? {
                roots.push(ReadRootSpec {
                    alias: None,
                    path: PathBuf::from(path),
                });
            }
            Ok(roots)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut entries = BTreeMap::new();
            while let Some((alias, path)) = map.next_entry::<String, String>()? {
                entries.insert(alias, path);
            }
            Ok(entries
                .into_iter()
                .map(|(alias, path)| ReadRootSpec {
                    alias: Some(alias),
                    path: PathBuf::from(path),
                })
                .collect())
        }
    }

    deserializer.deserialize_any(ExtraReadRootsVisitor)
}

fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct StringOrVecVisitor;

    impl<'de> Visitor<'de> for StringOrVecVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a string or an array of strings")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
            Ok(vec![value.to_owned()])
        }

        fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
            Ok(vec![value])
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut values = Vec::new();
            while let Some(item) = seq.next_element::<String>()? {
                values.push(item);
            }
            Ok(values)
        }
    }

    deserializer.deserialize_any(StringOrVecVisitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_toml_uses_safe_defaults() {
        let config = AppConfig::parse("").unwrap();
        assert_eq!(config.gateway.host, "127.0.0.1");
        assert_eq!(config.gateway.port, 3006);
        assert!(!config.gateway.allow_shell_exec);
        assert!(!config.gateway.enable_delegate);
        assert!(!config.gateway.allow_unrestricted_fs);
        assert!(!config.gateway.allow_read_image);
        assert_eq!(config.limits.max_timeout_ms, 18_000);
        assert_eq!(config.limits.max_response_bytes(), 96 * 1024);
        assert_eq!(config.limits.max_file_bytes(), 8 * 1024 * 1024);
        assert_eq!(config.limits.max_image_bytes(), 8 * 1024 * 1024);
        assert_eq!(config.limits.shell_timeout_ms, 60_000);
        assert_eq!(config.limits.shell_max_output_bytes(), 64 * 1024);
        assert_eq!(config.limits.snapshot_retention, 20);
        assert_eq!(config.file_ops.max_ops, 100);
        assert_eq!(config.file_ops.max_copy_files, 256);
        assert_eq!(config.file_ops.max_copy_bytes(), 128 * 1024 * 1024);
        assert_eq!(config.file_ops.max_walk_entries(), 2048);
        assert!(config.redaction.enabled);
        assert!(config.redaction.block_sensitive_files);
        assert!(config.presets.is_empty());
    }

    #[test]
    fn bytesize_fields_accept_human_readable_strings_and_integers() {
        let config = AppConfig::parse(
            r#"
[limits]
max_response_size = "256 KiB"
max_file_size = "16 MiB"
max_image_size = 4194304
shell_max_output_size = "128 KiB"

[file_ops]
max_ops = 500
max_copy_files = 1000
max_copy_size = "2 GiB"
"#,
        )
        .unwrap();

        assert_eq!(config.limits.max_response_bytes(), 256 * 1024);
        assert_eq!(config.limits.max_file_bytes(), 16 * 1024 * 1024);
        assert_eq!(config.limits.max_image_bytes(), 4 * 1024 * 1024);
        assert_eq!(config.limits.shell_max_output_bytes(), 128 * 1024);
        assert_eq!(config.file_ops.max_ops, 500);
        assert_eq!(config.file_ops.max_copy_files, 1000);
        assert_eq!(config.file_ops.max_copy_bytes(), 2 * 1024 * 1024 * 1024);
        assert_eq!(config.file_ops.max_walk_entries(), 8000);
    }

    #[test]
    fn rejects_legacy_flat_allowlist_fields_fail_closed() {
        let err =
            AppConfig::parse("allow_shell_exec = false\nmax_timeout_ms = 18000\n").unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    #[test]
    fn rejects_non_loopback_gateway_host() {
        let err = AppConfig::parse("[gateway]\nhost = \"0.0.0.0\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(_)));
    }

    #[test]
    fn rejects_zero_and_oversized_file_ops_limits() {
        assert!(AppConfig::parse("[file_ops]\nmax_ops = 0\n").is_err());
        assert!(AppConfig::parse("[file_ops]\nmax_copy_files = 0\n").is_err());
        assert!(AppConfig::parse("[file_ops]\nmax_copy_size = \"0 B\"\n").is_err());
        assert!(AppConfig::parse("[file_ops]\nmax_copy_size = \"100 GiB\"\n").is_err());
    }

    #[test]
    fn delegate_web_model_accepts_string_or_array() {
        let from_str = AppConfig::parse("[delegate]\nweb_model = \"Helium,Hydrogen\"\n").unwrap();
        assert_eq!(from_str.delegate.web_model, vec!["Helium,Hydrogen"]);

        let from_arr =
            AppConfig::parse("[delegate]\nweb_model = [\"Helium\", \"Hydrogen\"]\n").unwrap();
        assert_eq!(from_arr.delegate.web_model, vec!["Helium", "Hydrogen"]);
    }

    #[test]
    fn delegate_cdp_port_falls_back_to_browser_cdp_port() {
        let cfg = AppConfig::parse("[browser]\ncdp_port = 9333\n").unwrap();
        assert_eq!(cfg.effective_browser_cdp_port(None), 9333);
        assert_eq!(cfg.effective_delegate_cdp_port(None), 9333);
        assert_eq!(cfg.effective_delegate_cdp_port(Some(9444)), 9444);

        let split =
            AppConfig::parse("[browser]\ncdp_port = 9333\n[delegate]\ncdp_port = 9555\n").unwrap();
        assert_eq!(split.effective_browser_cdp_port(None), 9333);
        assert_eq!(split.effective_delegate_cdp_port(None), 9555);
    }

    #[test]
    fn bundled_config_template_parses_cleanly() {
        let cfg = AppConfig::parse(include_str!("../config.toml")).unwrap();
        assert!(cfg.presets.contains_key("cargo_check"));
        assert!(cfg.presets.contains_key("cargo_test"));
        assert!(cfg.presets.contains_key("git_readonly"));
        assert!(!cfg.gateway.allow_shell_exec);
    }
}
