use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::read_output::sha256_hex;

const APP_DIR: &str = "geminix";
const DEFAULT_ALLOWLIST_TOML: &str = include_str!("../allowlist.toml");

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppPathOverrides {
    pub config_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> io::Result<Self> {
        Self::resolve_with(&AppPathOverrides::default())
    }

    pub fn from_base(base: &Path) -> Self {
        Self {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            state_dir: base.join("state"),
            cache_dir: base.join("cache"),
            runtime_dir: base.join("runtime"),
        }
    }

    pub fn resolve_with(overrides: &AppPathOverrides) -> io::Result<Self> {
        Self::resolve_with_env(overrides, |key| env::var_os(key))
    }

    fn resolve_with_env(
        overrides: &AppPathOverrides,
        env_get: impl Fn(&str) -> Option<OsString>,
    ) -> io::Result<Self> {
        let config_dir = resolve_dir(
            overrides.config_dir.as_deref(),
            "GEMINIX_CONFIG_DIR",
            &env_get,
            || dirs::config_dir().map(|d| d.join(APP_DIR)),
            "config",
        )?;
        let data_dir = resolve_dir(
            overrides.data_dir.as_deref(),
            "GEMINIX_DATA_DIR",
            &env_get,
            || dirs::data_local_dir().map(|d| d.join(APP_DIR)),
            "data",
        )?;
        let state_dir = resolve_dir(
            overrides.state_dir.as_deref(),
            "GEMINIX_STATE_DIR",
            &env_get,
            || dirs::state_dir().map(|d| d.join(APP_DIR)),
            "state",
        )?;
        let cache_dir = resolve_dir(
            overrides.cache_dir.as_deref(),
            "GEMINIX_CACHE_DIR",
            &env_get,
            || dirs::cache_dir().map(|d| d.join(APP_DIR)),
            "cache",
        )?;
        let runtime_dir = resolve_dir(
            overrides.runtime_dir.as_deref(),
            "GEMINIX_RUNTIME_DIR",
            &env_get,
            || Some(dirs::runtime_dir().map_or_else(|| state_dir.join("run"), |d| d.join(APP_DIR))),
            "runtime",
        )?;

        Ok(Self {
            config_dir,
            data_dir,
            state_dir,
            cache_dir,
            runtime_dir,
        })
    }

    pub fn allowlist_file(&self) -> PathBuf {
        self.config_dir.join("allowlist.toml")
    }

    pub fn key_file(&self) -> PathBuf {
        self.data_dir.join("secret.key")
    }

    pub fn workspace_hash(canonical_root: &Path) -> String {
        let digest = sha256_hex(canonical_root.as_os_str().as_encoded_bytes());
        digest[..16].to_owned()
    }

    pub fn workspace_state_dir(&self, canonical_root: &Path) -> PathBuf {
        self.state_dir
            .join("workspaces")
            .join(Self::workspace_hash(canonical_root))
    }

    pub fn workspace_ledger_path(&self, canonical_root: &Path) -> PathBuf {
        self.workspace_state_dir(canonical_root).join("state.json")
    }

    pub fn workspace_snapshots_dir(&self, canonical_root: &Path) -> PathBuf {
        self.workspace_state_dir(canonical_root).join("snapshots")
    }

    pub fn workspace_tasks_path(&self, canonical_root: &Path) -> PathBuf {
        self.workspace_state_dir(canonical_root).join("tasks.json")
    }

    pub fn workspace_session_path(&self, canonical_root: &Path) -> PathBuf {
        self.workspace_state_dir(canonical_root)
            .join("delegate-session.json")
    }

    pub fn workspace_reports_dir(&self, canonical_root: &Path) -> PathBuf {
        self.workspace_state_dir(canonical_root).join("reports")
    }

    pub fn port_state_dir(&self, port: u16) -> PathBuf {
        self.state_dir.join("ports").join(port.to_string())
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }

    pub fn gateway_log_file(&self, port: u16) -> PathBuf {
        self.logs_dir().join(format!("gateway-{port}.log"))
    }

    pub fn worktrees_dir(&self) -> io::Result<PathBuf> {
        self.worktrees_dir_with_env(|key| env::var_os(key))
    }

    fn worktrees_dir_with_env(
        &self,
        env_get: impl Fn(&str) -> Option<OsString>,
    ) -> io::Result<PathBuf> {
        if let Some(raw) = env_get("GEMINIX_WORKTREE_CACHE").filter(|v| !v.is_empty()) {
            let path = PathBuf::from(raw);
            if path.is_absolute() {
                return Ok(path);
            }
            return Err(io::Error::other(
                "GEMINIX_WORKTREE_CACHE must be an absolute path",
            ));
        }
        Ok(self.cache_dir.join("worktrees"))
    }

    pub fn chrome_profile_dir(&self) -> PathBuf {
        self.cache_dir.join("chrome-profile")
    }

    pub fn runtime_hooks_dir(&self, port: u16) -> PathBuf {
        self.runtime_dir
            .join("ports")
            .join(port.to_string())
            .join("empty-hooks")
    }

    pub fn runtime_processes_file(&self) -> PathBuf {
        self.runtime_dir.join("processes.json")
    }

    pub fn protected_dirs(&self) -> Vec<PathBuf> {
        vec![
            self.config_dir.clone(),
            self.data_dir.clone(),
            self.state_dir.clone(),
            self.runtime_dir.clone(),
        ]
    }

    pub fn ensure_default_allowlist(path: &Path) -> io::Result<()> {
        if path.exists() {
            return Ok(());
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let mut temp = NamedTempFile::new_in(parent)?;
        temp.write_all(DEFAULT_ALLOWLIST_TOML.as_bytes())?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(path) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.error),
        }
    }
}

fn resolve_dir(
    override_dir: Option<&Path>,
    env_key: &str,
    env_get: &impl Fn(&str) -> Option<OsString>,
    default_fn: impl FnOnce() -> Option<PathBuf>,
    label: &str,
) -> io::Result<PathBuf> {
    if let Some(path) = override_dir {
        if path.as_os_str().is_empty() {
            return Err(io::Error::other(format!(
                "{label} override cannot be empty"
            )));
        }
        return std::path::absolute(path);
    }
    if let Some(raw) = env_get(env_key).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(io::Error::other(format!(
                "{env_key} must be an absolute path"
            )));
        }
        return Ok(path);
    }
    default_fn().ok_or_else(|| io::Error::other(format!("could not resolve geminix {label} dir")))
}

/// Returns the first path among `path` and its immediate parent that is a symbolic link.
pub fn find_storage_symlink(path: &Path) -> Option<PathBuf> {
    [path.parent(), Some(path)]
        .into_iter()
        .flatten()
        .find(|candidate| {
            fs::symlink_metadata(candidate).is_ok_and(|metadata| metadata.file_type().is_symlink())
        })
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    #[test]
    fn overrides_take_priority_over_env_vars() {
        let temp = tempdir().unwrap();
        let cfg = temp.path().join("cfg");
        let data = temp.path().join("data");
        let state = temp.path().join("state");
        let cache = temp.path().join("cache");
        let runtime = temp.path().join("runtime");

        let env_map: HashMap<&str, OsString> = [
            ("GEMINIX_CONFIG_DIR", OsString::from("/env/cfg")),
            ("GEMINIX_DATA_DIR", OsString::from("/env/data")),
            ("GEMINIX_STATE_DIR", OsString::from("/env/state")),
            ("GEMINIX_CACHE_DIR", OsString::from("/env/cache")),
            ("GEMINIX_RUNTIME_DIR", OsString::from("/env/runtime")),
        ]
        .into_iter()
        .collect();

        let overrides = AppPathOverrides {
            config_dir: Some(cfg.clone()),
            data_dir: Some(data.clone()),
            state_dir: Some(state.clone()),
            cache_dir: Some(cache.clone()),
            runtime_dir: Some(runtime.clone()),
        };

        let paths =
            AppPaths::resolve_with_env(&overrides, |key| env_map.get(key).cloned()).unwrap();
        assert_eq!(paths.config_dir, cfg);
        assert_eq!(paths.data_dir, data);
        assert_eq!(paths.state_dir, state);
        assert_eq!(paths.cache_dir, cache);
        assert_eq!(paths.runtime_dir, runtime);
        assert_eq!(paths.allowlist_file(), cfg.join("allowlist.toml"));
        assert_eq!(paths.key_file(), data.join("secret.key"));
        assert_eq!(paths.port_state_dir(3006), state.join("ports").join("3006"));
        assert_eq!(paths.logs_dir(), state.join("logs"));
        assert_eq!(
            paths.gateway_log_file(3006),
            state.join("logs").join("gateway-3006.log")
        );
        assert_eq!(
            paths.runtime_hooks_dir(3006),
            runtime.join("ports").join("3006").join("empty-hooks")
        );
        assert_eq!(
            paths.runtime_processes_file(),
            runtime.join("processes.json")
        );
        assert_eq!(paths.chrome_profile_dir(), cache.join("chrome-profile"));
    }

    #[test]
    fn env_vars_resolve_and_reject_relative_paths() {
        let env_map: HashMap<&str, OsString> = [
            ("GEMINIX_CONFIG_DIR", OsString::from("/tmp/gx-cfg")),
            ("GEMINIX_DATA_DIR", OsString::from("/tmp/gx-data")),
            ("GEMINIX_STATE_DIR", OsString::from("/tmp/gx-state")),
            ("GEMINIX_CACHE_DIR", OsString::from("/tmp/gx-cache")),
            ("GEMINIX_RUNTIME_DIR", OsString::from("/tmp/gx-run")),
        ]
        .into_iter()
        .collect();

        let paths = AppPaths::resolve_with_env(&AppPathOverrides::default(), |key| {
            env_map.get(key).cloned()
        })
        .unwrap();
        assert_eq!(paths.config_dir, PathBuf::from("/tmp/gx-cfg"));
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/gx-data"));
        assert_eq!(paths.state_dir, PathBuf::from("/tmp/gx-state"));
        assert_eq!(paths.cache_dir, PathBuf::from("/tmp/gx-cache"));
        assert_eq!(paths.runtime_dir, PathBuf::from("/tmp/gx-run"));
        assert_eq!(
            paths
                .worktrees_dir_with_env(|key| {
                    (key == "GEMINIX_WORKTREE_CACHE").then(|| OsString::from("/tmp/custom-wt"))
                })
                .unwrap(),
            PathBuf::from("/tmp/custom-wt")
        );
        assert_eq!(
            paths.worktrees_dir_with_env(|_| None).unwrap(),
            PathBuf::from("/tmp/gx-cache/worktrees")
        );
        assert!(
            paths
                .worktrees_dir_with_env(|key| {
                    (key == "GEMINIX_WORKTREE_CACHE").then(|| OsString::from("relative/wt"))
                })
                .is_err()
        );

        let bad_env: HashMap<&str, OsString> =
            [("GEMINIX_STATE_DIR", OsString::from("relative/state"))]
                .into_iter()
                .collect();
        assert!(
            AppPaths::resolve_with_env(&AppPathOverrides::default(), |key| {
                bad_env.get(key).cloned()
            })
            .is_err()
        );
    }

    #[test]
    fn workspace_hash_and_derived_paths_are_stable() {
        let a = Path::new("/tmp/workspace-a");
        let b = Path::new("/tmp/workspace-b");
        let hash_a = AppPaths::workspace_hash(a);
        let hash_b = AppPaths::workspace_hash(b);
        assert_eq!(hash_a.len(), 16);
        assert!(hash_a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(hash_a, AppPaths::workspace_hash(a));
        assert_ne!(hash_a, hash_b);

        let paths = AppPaths {
            config_dir: PathBuf::from("/cfg"),
            data_dir: PathBuf::from("/data"),
            state_dir: PathBuf::from("/state"),
            cache_dir: PathBuf::from("/cache"),
            runtime_dir: PathBuf::from("/run"),
        };
        let ws = paths.workspace_state_dir(a);
        assert_eq!(ws, PathBuf::from(format!("/state/workspaces/{hash_a}")));
        assert_eq!(paths.workspace_ledger_path(a), ws.join("state.json"));
        assert_eq!(paths.workspace_snapshots_dir(a), ws.join("snapshots"));
        assert_eq!(paths.workspace_tasks_path(a), ws.join("tasks.json"));
        assert_eq!(
            paths.workspace_session_path(a),
            ws.join("delegate-session.json")
        );
        assert_eq!(paths.workspace_reports_dir(a), ws.join("reports"));
    }

    #[test]
    fn protected_dirs_contains_config_data_state_runtime() {
        let paths = AppPaths {
            config_dir: PathBuf::from("/cfg"),
            data_dir: PathBuf::from("/data"),
            state_dir: PathBuf::from("/state"),
            cache_dir: PathBuf::from("/cache"),
            runtime_dir: PathBuf::from("/run"),
        };
        assert_eq!(
            paths.protected_dirs(),
            vec![
                PathBuf::from("/cfg"),
                PathBuf::from("/data"),
                PathBuf::from("/state"),
                PathBuf::from("/run"),
            ]
        );
    }

    #[test]
    fn ensure_default_allowlist_creates_without_overwriting() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("nested").join("allowlist.toml");
        assert!(!path.exists());
        AppPaths::ensure_default_allowlist(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), DEFAULT_ALLOWLIST_TOML);

        fs::write(&path, "custom = true\n").unwrap();
        AppPaths::ensure_default_allowlist(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "custom = true\n");
    }
}
