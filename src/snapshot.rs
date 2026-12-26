use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::Duration;

use chrono::Local;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::paths::AppPaths;
use crate::sandbox::{SandboxError, SandboxPath};

pub const SNAPSHOT_RETENTION: usize = 20;
const MANIFEST_FILE: &str = "manifest.json";
const CONTENT_DIR: &str = "content";

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("invalid snapshot id: {0}")]
    InvalidSnapshotId(String),
    #[error("invalid relative path in snapshot manifest: {0}")]
    InvalidManifestPath(PathBuf),
    #[error("snapshot target is not a regular file: {0}")]
    NotAFile(PathBuf),
    #[error("snapshot directory contains an unsafe symbolic link: {0}")]
    UnsafeSymlink(PathBuf),
    #[error("no snapshots are available to restore")]
    NoSnapshots,
}

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotManifest {
    files: Vec<SnapshotEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotEntry {
    original_relative_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_absolute_path: Option<String>,
    existed: bool,
}

/// Stores pre-write copies and restores files from a selected snapshot.
#[derive(Clone, Debug)]
pub struct SnapshotManager {
    sandbox: SandboxPath,
    snapshots_dir: PathBuf,
    retention: usize,
}

impl SnapshotManager {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, SnapshotError> {
        Self::with_sandbox(SandboxPath::new(root)?)
    }

    pub fn new_at(
        root: impl AsRef<Path>,
        snapshots_dir: impl Into<PathBuf>,
    ) -> Result<Self, SnapshotError> {
        Ok(Self::with_sandbox_at(
            SandboxPath::new(root)?,
            snapshots_dir.into(),
        ))
    }

    pub fn with_sandbox(sandbox: SandboxPath) -> Result<Self, SnapshotError> {
        let snapshots_dir = AppPaths::resolve()?.workspace_snapshots_dir(sandbox.root());
        Ok(Self {
            sandbox,
            snapshots_dir,
            retention: SNAPSHOT_RETENTION,
        })
    }

    pub fn with_sandbox_at(sandbox: SandboxPath, snapshots_dir: PathBuf) -> Self {
        Self {
            sandbox,
            snapshots_dir,
            retention: SNAPSHOT_RETENTION,
        }
    }

    #[must_use]
    pub fn with_retention(mut self, retention: usize) -> Self {
        self.retention = retention.max(1);
        self
    }

    pub fn retention(&self) -> usize {
        self.retention
    }

    pub fn snapshots_dir(&self) -> &Path {
        &self.snapshots_dir
    }

    pub fn create_snapshot(&self, files: &[PathBuf]) -> Result<String, SnapshotError> {
        let trash_root = self.trash_root(true)?;
        let (snapshot_id, snapshot_dir) = self.create_snapshot_dir(&trash_root)?;

        let result = (|| {
            let mut manifest = SnapshotManifest { files: Vec::new() };
            for (index, requested_path) in files.iter().enumerate() {
                let resolved = self.sandbox.resolve_for_write(requested_path)?;
                let (relative, original_absolute_path) =
                    if let Ok(rel) = resolved.strip_prefix(self.sandbox.root()) {
                        let rel = rel.to_path_buf();
                        validate_relative_path(&rel)?;
                        (rel, None)
                    } else if self.sandbox.is_unrestricted() {
                        let abs = crate::sandbox::strip_verbatim_prefix(&resolved)
                            .display()
                            .to_string();
                        let file_name = resolved
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .filter(|name| !name.is_empty())
                            .unwrap_or_else(|| "file".to_owned());
                        let safe_rel = PathBuf::from(format!("external/{index}_{file_name}"));
                        validate_relative_path(&safe_rel)?;
                        (safe_rel, Some(abs))
                    } else {
                        return Err(SandboxError::OutsideRoot(resolved).into());
                    };

                let exists = match fs::metadata(&resolved) {
                    Ok(metadata) if metadata.is_file() => true,
                    Ok(_) => return Err(SnapshotError::NotAFile(resolved)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                    Err(error) => return Err(error.into()),
                };

                if exists {
                    let backup = snapshot_dir.join(CONTENT_DIR).join(&relative);
                    let parent = backup
                        .parent()
                        .ok_or_else(|| SnapshotError::InvalidManifestPath(relative.clone()))?;
                    fs::create_dir_all(parent)?;
                    fs::copy(&resolved, &backup)?;
                }

                manifest.files.push(SnapshotEntry {
                    original_relative_path: relative,
                    original_absolute_path,
                    existed: exists,
                });
            }

            let manifest_path = snapshot_dir.join(MANIFEST_FILE);
            let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
            fs::write(manifest_path, manifest_bytes)?;
            Ok(())
        })();

        if let Err(error) = result {
            let _ = fs::remove_dir_all(&snapshot_dir);
            return Err(error);
        }

        self.cleanup_old_snapshots(&trash_root)?;
        Ok(snapshot_id)
    }

    /// Expose the existing selection logic so callers can ledger the exact id.
    pub fn most_recent_id(&self) -> Result<String, SnapshotError> {
        self.latest_snapshot_id(&self.trash_root(false)?)
    }

    /// Restore a named snapshot, or the most recent snapshot when omitted.
    pub fn restore_snapshot(&self, snapshot_id: Option<&str>) -> Result<(), SnapshotError> {
        let trash_root = self.trash_root(false)?;
        let id = match snapshot_id {
            Some(id) if valid_snapshot_id(id) => id.to_owned(),
            Some(id) => return Err(SnapshotError::InvalidSnapshotId(id.to_owned())),
            None => self.latest_snapshot_id(&trash_root)?,
        };
        let snapshot_dir = trash_root.join(&id);
        if !snapshot_dir.is_dir() {
            return Err(SnapshotError::InvalidSnapshotId(id));
        }

        let manifest_path = snapshot_dir.join(MANIFEST_FILE);
        let manifest: SnapshotManifest = serde_json::from_slice(&fs::read(manifest_path)?)?;
        let canonical_snapshot = fs::canonicalize(&snapshot_dir)?;
        let content_root = canonical_snapshot.join(CONTENT_DIR);

        for entry in manifest.files {
            validate_relative_path(&entry.original_relative_path)?;
            let target = if let Some(abs) = &entry.original_absolute_path {
                if !self.sandbox.is_unrestricted() {
                    return Err(SandboxError::OutsideRoot(PathBuf::from(abs)).into());
                }
                let abs_path = PathBuf::from(abs);
                self.reject_symlink_leaf(&abs_path)?;
                self.sandbox.resolve_for_write(&abs_path)?
            } else {
                let lexical_target = self.sandbox.root().join(&entry.original_relative_path);
                self.reject_symlink_leaf(&lexical_target)?;
                self.sandbox.resolve_for_write(&lexical_target)?
            };

            if entry.existed {
                let backup_path = content_root.join(&entry.original_relative_path);
                let canonical_backup = fs::canonicalize(&backup_path)?;
                if !canonical_backup.starts_with(canonical_snapshot.join(CONTENT_DIR)) {
                    return Err(SnapshotError::InvalidManifestPath(
                        entry.original_relative_path,
                    ));
                }
                self.restore_file_atomically(&canonical_backup, &target)?;
            } else {
                match fs::symlink_metadata(&target) {
                    Ok(metadata) if metadata.is_file() => fs::remove_file(target)?,
                    Ok(_) => return Err(SnapshotError::NotAFile(target)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }

        Ok(())
    }

    fn trash_root(&self, create: bool) -> Result<PathBuf, SnapshotError> {
        if let Some(parent) = self.snapshots_dir.parent()
            && !parent.as_os_str().is_empty()
            && fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return Err(SnapshotError::UnsafeSymlink(parent.to_path_buf()));
        }
        match fs::symlink_metadata(&self.snapshots_dir) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(SnapshotError::UnsafeSymlink(self.snapshots_dir.clone()));
            }
            Ok(metadata) if !metadata.file_type().is_dir() => {
                return Err(SnapshotError::NotAFile(self.snapshots_dir.clone()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        if create {
            fs::create_dir_all(&self.snapshots_dir)?;
            match fs::symlink_metadata(&self.snapshots_dir)? {
                metadata if metadata.file_type().is_symlink() => {
                    return Err(SnapshotError::UnsafeSymlink(self.snapshots_dir.clone()));
                }
                metadata if !metadata.file_type().is_dir() => {
                    return Err(SnapshotError::NotAFile(self.snapshots_dir.clone()));
                }
                _ => {}
            }
        }
        Ok(self.snapshots_dir.clone())
    }

    fn create_snapshot_dir(&self, trash_root: &Path) -> Result<(String, PathBuf), SnapshotError> {
        loop {
            let snapshot_id = Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
            let snapshot_dir = trash_root.join(&snapshot_id);
            match fs::create_dir(&snapshot_dir) {
                Ok(()) => return Ok((snapshot_id, snapshot_dir)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    // Snapshot ids have millisecond precision; wait for the next
                    // tick rather than replacing an existing snapshot.
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn latest_snapshot_id(&self, trash_root: &Path) -> Result<String, SnapshotError> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(trash_root)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if !file_type.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if valid_snapshot_id(&id) && entry.path().join(MANIFEST_FILE).is_file() {
                ids.push(id);
            }
        }
        ids.sort();
        ids.pop().ok_or(SnapshotError::NoSnapshots)
    }

    fn cleanup_old_snapshots(&self, trash_root: &Path) -> Result<(), SnapshotError> {
        let mut snapshots = Vec::new();
        for entry in fs::read_dir(trash_root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if valid_snapshot_id(&id) && entry.path().join(MANIFEST_FILE).is_file() {
                snapshots.push((id, entry.path()));
            }
        }
        snapshots.sort_by(|left, right| left.0.cmp(&right.0));
        let excess = snapshots.len().saturating_sub(self.retention);
        for (_, old_snapshot) in snapshots.into_iter().take(excess) {
            fs::remove_dir_all(old_snapshot)?;
        }
        Ok(())
    }

    fn reject_symlink_leaf(&self, path: &Path) -> Result<(), SnapshotError> {
        if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(SnapshotError::UnsafeSymlink(path.to_path_buf()));
        }
        Ok(())
    }

    fn restore_file_atomically(&self, source: &Path, target: &Path) -> Result<(), SnapshotError> {
        let lexical_target = self
            .sandbox
            .root()
            .join(target.strip_prefix(self.sandbox.root()).unwrap_or(target));
        self.reject_symlink_leaf(&lexical_target)?;

        let safe_target = self.sandbox.resolve_for_write(target)?;
        let parent = safe_target
            .parent()
            .ok_or_else(|| SnapshotError::InvalidManifestPath(safe_target.clone()))?;
        fs::create_dir_all(parent)?;
        // Re-resolve after creating parent directories so a newly introduced
        // symlink cannot redirect the write outside the sandbox.
        let safe_target = self.sandbox.resolve_for_write(&safe_target)?;
        let parent = safe_target
            .parent()
            .ok_or_else(|| SnapshotError::InvalidManifestPath(safe_target.clone()))?;

        let mut temporary = NamedTempFile::new_in(parent)?;
        let mut backup = File::open(source)?;
        let permissions = backup.metadata()?.permissions();
        io::copy(&mut backup, &mut temporary)?;
        temporary.as_file().set_permissions(permissions)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&safe_target)
            .map_err(|persist_error| persist_error.error)?;
        Ok(())
    }
}

fn valid_snapshot_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 19
        && bytes[8] == b'_'
        && bytes[15] == b'_'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 8 || index == 15 || byte.is_ascii_digit())
}

fn validate_relative_path(path: &Path) -> Result<(), SnapshotError> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(SnapshotError::InvalidManifestPath(path.to_path_buf()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::tempdir;

    use super::{SnapshotError, SnapshotManager};

    #[test]
    fn creates_snapshot_and_restores_original_contents() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let snapshots_dir = state.path().join("snapshots");
        let file = temp.path().join("资料.txt");
        fs::write(&file, "原始内容").unwrap();
        let manager = SnapshotManager::new_at(temp.path(), &snapshots_dir).unwrap();
        assert_eq!(manager.snapshots_dir(), snapshots_dir.as_path());

        let snapshot_id = manager
            .create_snapshot(std::slice::from_ref(&PathBuf::from("资料.txt")))
            .unwrap();
        assert!(!temp.path().join(".mcp-trash").exists());
        assert!(snapshots_dir.join(&snapshot_id).is_dir());
        fs::write(&file, "修改后的内容").unwrap();
        manager.restore_snapshot(Some(&snapshot_id)).unwrap();

        assert_eq!(fs::read_to_string(file).unwrap(), "原始内容");
    }

    #[test]
    fn rollback_removes_files_that_did_not_exist_before_snapshot() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let manager = SnapshotManager::new_at(temp.path(), state.path().join("snapshots")).unwrap();
        let target = PathBuf::from("new.txt");
        manager
            .create_snapshot(std::slice::from_ref(&target))
            .unwrap();
        fs::write(temp.path().join(&target), "created later").unwrap();

        manager.restore_snapshot(None).unwrap();
        assert!(!temp.path().join(target).exists());
    }

    #[cfg(unix)]
    #[test]
    fn rollback_restores_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let file = temp.path().join("script.sh");
        fs::write(&file, "#!/bin/sh\necho v1\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();

        let manager = SnapshotManager::new_at(temp.path(), state.path().join("snapshots")).unwrap();
        let snapshot_id = manager
            .create_snapshot(std::slice::from_ref(&PathBuf::from("script.sh")))
            .unwrap();

        fs::write(&file, "#!/bin/sh\necho v2\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

        manager.restore_snapshot(Some(&snapshot_id)).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "#!/bin/sh\necho v1\n");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_snapshots_dir_and_parent() {
        let temp = tempdir().unwrap();
        let state = tempdir().unwrap();
        let real_dir = state.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        let link_dir = state.path().join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let manager = SnapshotManager::new_at(temp.path(), &link_dir).unwrap();
        assert!(matches!(
            manager.create_snapshot(&[PathBuf::from("a.txt")]),
            Err(SnapshotError::UnsafeSymlink(_))
        ));

        let parent_link_manager =
            SnapshotManager::new_at(temp.path(), link_dir.join("snapshots")).unwrap();
        assert!(matches!(
            parent_link_manager.create_snapshot(&[PathBuf::from("a.txt")]),
            Err(SnapshotError::UnsafeSymlink(_))
        ));
    }
}
