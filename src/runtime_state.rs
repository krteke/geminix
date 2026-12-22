use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;

use crate::delegate::DelegateReport;
use crate::process::process_alive_with_starttime;

const LEASE: &str = "isolation_lease.json";
const TAB_LEASES: &str = "tab_leases.json";
const COOLDOWNS: &str = "model_cooldowns.json";
pub const DEFAULT_RETRY_AFTER_SEC: u64 = 600;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ManagedTaskRequest {
    pub isolate: bool,
    pub base_ref: Option<String>,
    pub export_patch_only: bool,
    pub share_cargo_target: bool,
    pub timeout_sec: u64,
    pub worker_pid: Option<u32>,
}

impl Default for ManagedTaskRequest {
    fn default() -> Self {
        Self {
            isolate: false,
            base_ref: None,
            export_patch_only: false,
            share_cargo_target: false,
            timeout_sec: 600,
            worker_pid: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Isolation {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base: String,
    pub export_patch_only: bool,
    pub cargo_target_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Lease {
    pub task_id: String,
    pub original_root: PathBuf,
    pub active_root: PathBuf,
    pub worker_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_starttime: Option<u64>,
    #[serde(with = "datetime")]
    pub expires_at: DateTime<Utc>,
    #[serde(flatten)]
    pub isolation: Option<Isolation>,
}

impl Lease {
    pub fn orphaned(&self) -> bool {
        match self.worker_pid {
            Some(pid) => !process_alive_with_starttime(pid, self.worker_starttime),
            None => self.expires_at <= Utc::now(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct IsolationResult {
    pub isolation_branch: String,
    pub commit_sha: Option<String>,
    pub diff_stat: String,
    pub merge_command: Option<String>,
    pub patch_path: Option<PathBuf>,
}

pub struct RuntimeState {
    dir: PathBuf,
    reports: PathBuf,
    hooks: PathBuf,
    cooldown_lock: Mutex<()>,
}

impl RuntimeState {
    pub fn open(state_port_dir: &Path, hooks_dir: &Path) -> io::Result<Self> {
        let dir = make_directory(state_port_dir)?;
        let reports = make_directory(&dir.join("reports"))?;
        let hooks = make_directory_with_mode(hooks_dir, 0o700)?;
        if hooks.read_dir()?.next().is_some() {
            return Err(io::Error::other(
                "runtime empty-hooks directory must be empty",
            ));
        }
        Ok(Self {
            dir,
            reports,
            hooks,
            cooldown_lock: Mutex::new(()),
        })
    }

    pub fn tasks_path(&self) -> PathBuf {
        self.dir.join("tasks.json")
    }

    pub fn hooks(&self) -> &Path {
        &self.hooks
    }

    pub fn reports(&self) -> &Path {
        &self.reports
    }

    pub fn lease(&self) -> io::Result<Option<Lease>> {
        let lease: Option<Lease> = read_json(&self.dir.join(LEASE), 64 * 1024)?;
        if let Some(lease) = &lease {
            validate_task_id(&lease.task_id)?;
            if !lease.original_root.is_absolute() || !lease.active_root.is_absolute() {
                return Err(io::Error::other("invalid isolation lease roots"));
            }
            if let Some(isolation) = &lease.isolation
                && (isolation.branch != format!("geminix/{}", lease.task_id)
                    || !isolation.worktree_path.is_absolute()
                    || !isolation.repo_root.is_absolute()
                    || isolation.worktree_path.file_name().and_then(|p| p.to_str())
                        != Some(&lease.task_id)
                    || isolation.worktree_path.starts_with(&isolation.repo_root)
                    || !lease.active_root.starts_with(&isolation.worktree_path))
            {
                return Err(io::Error::other("invalid isolation lease worktree"));
            }
        }
        Ok(lease)
    }

    pub fn set_lease(&self, lease: &Lease) -> io::Result<()> {
        write_json(&self.dir.join(LEASE), lease)
    }

    pub fn clear_lease(&self) -> io::Result<()> {
        fs::remove_file(self.dir.join(LEASE))
    }

    pub fn tab_leases(&self) -> io::Result<Vec<crate::delegate::TabLease>> {
        Ok(read_json(&self.dir.join(TAB_LEASES), 256 * 1024)?.unwrap_or_default())
    }

    pub fn set_tab_leases(&self, leases: &[crate::delegate::TabLease]) -> io::Result<()> {
        write_json(&self.dir.join(TAB_LEASES), &leases)
    }

    pub fn full_report_path(&self, id: &str) -> io::Result<PathBuf> {
        validate_task_id(id)?;
        Ok(self.reports.join(format!("{id}.json")))
    }

    pub fn completed_report(&self, id: &str) -> io::Result<Option<DelegateReport>> {
        validate_task_id(id)?;
        read_json(
            &self.reports.join(format!("{id}.compact.json")),
            1024 * 1024,
        )
    }

    pub fn set_completed_report(&self, report: &DelegateReport) -> io::Result<()> {
        validate_task_id(&report.task_id)?;
        write_json(
            &self
                .reports
                .join(format!("{}.compact.json", report.task_id)),
            report,
        )
    }

    pub fn cooldowns(&self) -> io::Result<BTreeMap<String, u64>> {
        let _guard = self.cooldown_lock.lock().expect("cooldown lock");
        let now = Utc::now();
        Ok(self
            .load_cooldowns()?
            .into_iter()
            .filter_map(|(model, until)| {
                let millis = (until - now).num_milliseconds();
                (millis > 0).then(|| (model, (millis as u64).div_ceil(1000)))
            })
            .collect())
    }

    pub fn record_cooldown(&self, model: &str, retry_after_sec: u64) -> io::Result<()> {
        let model = normalize_model(model);
        if model.is_empty() || model.len() > 128 || model.chars().any(char::is_control) {
            return Err(io::Error::other("invalid model name"));
        }
        let _guard = self.cooldown_lock.lock().expect("cooldown lock");
        let now = Utc::now();
        let until = now + TimeDelta::seconds(retry_after_sec.clamp(1, 86400) as i64);
        let mut cooldowns = self.load_cooldowns()?;
        cooldowns.retain(|_, until| *until > now);
        cooldowns
            .entry(model)
            .and_modify(|value| *value = (*value).max(until))
            .or_insert(until);
        let persisted: BTreeMap<_, _> = cooldowns
            .into_iter()
            .map(|(model, until)| (model, until.to_rfc3339()))
            .collect();
        write_json(&self.dir.join(COOLDOWNS), &persisted)
    }

    fn load_cooldowns(&self) -> io::Result<BTreeMap<String, DateTime<Utc>>> {
        let persisted: BTreeMap<String, String> =
            read_json(&self.dir.join(COOLDOWNS), 256 * 1024)?.unwrap_or_default();
        persisted
            .into_iter()
            .map(|(model, until)| Ok((model, until.parse().map_err(io::Error::other)?)))
            .collect()
    }
}

mod datetime {
    use chrono::{DateTime, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        value: &DateTime<Utc>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_rfc3339())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DateTime<Utc>, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

pub fn normalize_model(model: &str) -> String {
    model
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn validate_task_id(id: &str) -> io::Result<()> {
    if id.len() < 3
        || id.len() > 80
        || !(id.starts_with("t_") || id.starts_with("task_"))
        || !id.split_once('_').is_some_and(|(_, suffix)| {
            suffix
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'_')
        })
    {
        return Err(io::Error::other("invalid task ID"));
    }
    Ok(())
}

pub fn new_managed_id() -> String {
    use std::fmt::Write as _;

    let mut bytes = [0u8; 16];
    rand::fill(&mut bytes);
    let mut id = String::from("t_");
    for byte in bytes {
        write!(id, "{byte:02x}").expect("writing to String");
    }
    id
}

pub fn make_directory(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => {
            return Err(io::Error::other(
                "runtime path must be an ordinary directory",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path)?,
        Err(error) => return Err(error),
    }
    let canonical = fs::canonicalize(path)?;
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let expected = fs::canonicalize(parent)?.join(name);
        if canonical != expected {
            return Err(io::Error::other(
                "runtime directory resolves through a link",
            ));
        }
    }
    Ok(canonical)
}

fn make_directory_with_mode(path: &Path, mode: u32) -> io::Result<PathBuf> {
    let canonical = make_directory(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&canonical, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(canonical)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing runtime directory"))?;
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

fn read_json<T: DeserializeOwned>(path: &Path, limit: usize) -> io::Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Err(io::Error::other("runtime record must be a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::other("runtime record exceeds its size limit"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::{Lease, make_directory};
    use crate::process::read_proc_starttime;
    use chrono::{TimeDelta, Utc};
    use std::fs;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_runtime_directory() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("target");
        let link = temp.path().join("link");
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(make_directory(&link).is_err());
    }

    #[test]
    fn lease_orphaned_checks_worker_starttime_against_pid_reuse() {
        let pid = std::process::id();
        let start = read_proc_starttime(pid).expect("self proc starttime");
        let make_lease = |worker_starttime| Lease {
            task_id: "task_test".into(),
            original_root: PathBuf::from("/tmp"),
            active_root: PathBuf::from("/tmp"),
            worker_pid: Some(pid),
            worker_starttime,
            expires_at: Utc::now() + TimeDelta::seconds(60),
            isolation: None,
        };
        assert!(!make_lease(Some(start)).orphaned());
        assert!(make_lease(Some(start.wrapping_add(1))).orphaned());
    }
}
