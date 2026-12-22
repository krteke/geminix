use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::redact::Redactor;
use crate::sandbox::{ReadRootSpec, SandboxError, SandboxPath, strip_verbatim_prefix};

use super::{DelegateError, DelegateErrorKind};

pub const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct WorkspaceReadRoot {
    pub alias: String,
    pub root: String,
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct WorkspaceInfoResponse {
    pub root: String,
    #[serde(default)]
    pub unrestricted_fs: bool,
    #[serde(default)]
    pub read_roots: Vec<WorkspaceReadRoot>,
    #[serde(default)]
    pub protected_paths: Vec<String>,
    #[serde(default)]
    pub redaction: crate::redact::RedactionConfig,
    #[serde(default)]
    pub redaction_key_file: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct AttachmentPolicy {
    pub workspace_root: PathBuf,
    pub read_roots: Vec<ReadRootSpec>,
    pub protected_paths: Vec<PathBuf>,
    pub unrestricted_fs: bool,
    pub attach_any: bool,
}

fn raw_has_parent_dir(raw: &str) -> bool {
    Path::new(raw)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

fn map_sandbox_err(raw: &str, err: SandboxError) -> DelegateError {
    DelegateError::new(
        DelegateErrorKind::LocalError,
        format!("attachment '{raw}' rejected: {err}"),
    )
}

impl AttachmentPolicy {
    pub fn resolve_and_validate(
        &self,
        raw_paths: &[String],
    ) -> Result<Vec<PathBuf>, DelegateError> {
        self.resolve(raw_paths, &Redactor::default())
    }

    pub(super) fn resolve(
        &self,
        raw_paths: &[String],
        redactor: &Redactor,
    ) -> Result<Vec<PathBuf>, DelegateError> {
        self.resolve_with_limit(raw_paths, redactor, MAX_ATTACHMENT_BYTES)
    }

    pub(super) fn resolve_with_cwd(
        &self,
        raw_paths: &[String],
        redactor: &Redactor,
        client_cwd: Option<&Path>,
    ) -> Result<Vec<PathBuf>, DelegateError> {
        self.resolve_with_cwd_and_limit(raw_paths, redactor, client_cwd, MAX_ATTACHMENT_BYTES)
    }

    pub(crate) fn resolve_with_limit(
        &self,
        raw_paths: &[String],
        redactor: &Redactor,
        max_bytes: u64,
    ) -> Result<Vec<PathBuf>, DelegateError> {
        self.resolve_with_cwd_and_limit(raw_paths, redactor, None, max_bytes)
    }

    pub(crate) fn resolve_with_cwd_and_limit(
        &self,
        raw_paths: &[String],
        redactor: &Redactor,
        client_cwd: Option<&Path>,
        max_bytes: u64,
    ) -> Result<Vec<PathBuf>, DelegateError> {
        if raw_paths.is_empty() {
            return Ok(Vec::new());
        }

        let sandbox = SandboxPath::new(&self.workspace_root)
            .map_err(|e| {
                DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!(
                        "invalid workspace root {}: {e}",
                        self.workspace_root.display()
                    ),
                )
            })?
            .with_protected_paths(self.protected_paths.clone())
            .with_allow_broad_read_root(true)
            .with_read_roots(self.read_roots.clone())
            .map_err(|e| {
                DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("invalid read roots in attachment policy: {e}"),
                )
            })?
            .with_unrestricted(self.unrestricted_fs || self.attach_any);

        let mut resolved_out = Vec::with_capacity(raw_paths.len());

        for raw in raw_paths {
            if raw.trim().is_empty() {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    "attachment path cannot be empty or whitespace-only",
                ));
            }

            let canonical = if !self.attach_any {
                let resolved = if raw.starts_with('@') {
                    sandbox
                        .resolve_existing_readable(raw)
                        .map_err(|e| map_sandbox_err(raw, e))?
                } else {
                    match sandbox.resolve_existing_readable(raw) {
                        Ok(ok) => ok,
                        Err(SandboxError::Io(ref io_err))
                            if io_err.kind() == ErrorKind::NotFound
                                && !Path::new(raw).is_absolute()
                                && !raw_has_parent_dir(raw) =>
                        {
                            let fallback_cwd = client_cwd
                                .map(PathBuf::from)
                                .or_else(|| std::env::current_dir().ok());
                            if let Some(cwd_candidate) =
                                fallback_cwd.map(|cwd| cwd.join(raw)).filter(|p| p.exists())
                            {
                                let canon = fs::canonicalize(&cwd_candidate).map_err(|e| {
                                    DelegateError::new(
                                        DelegateErrorKind::LocalError,
                                        format!("attachment '{raw}' cannot be resolved: {e}"),
                                    )
                                })?;
                                sandbox
                                    .resolve_existing_readable(&canon)
                                    .map_err(|e| map_sandbox_err(raw, e))?
                            } else {
                                return Err(map_sandbox_err(
                                    raw,
                                    SandboxError::Io(std::io::Error::new(
                                        ErrorKind::NotFound,
                                        io_err.to_string(),
                                    )),
                                ));
                            }
                        }
                        Err(e) => return Err(map_sandbox_err(raw, e)),
                    }
                };

                if redactor.is_sensitive_read(Path::new(raw), &resolved.path) {
                    return Err(DelegateError::new(
                        DelegateErrorKind::LocalError,
                        format!(
                            "refusing to attach sensitive file '{raw}'; pass --attach-any to explicitly override"
                        ),
                    ));
                }

                resolved.path
            } else if raw.starts_with('@') {
                sandbox
                    .resolve_existing_readable(raw)
                    .map_err(|e| map_sandbox_err(raw, e))?
                    .path
            } else {
                let fallback_cwd = client_cwd
                    .map(PathBuf::from)
                    .or_else(|| std::env::current_dir().ok());
                let candidate = if Path::new(raw).is_absolute() {
                    PathBuf::from(raw)
                } else if let Some(cwd_candidate) =
                    fallback_cwd.map(|cwd| cwd.join(raw)).filter(|p| p.exists())
                {
                    cwd_candidate
                } else {
                    self.workspace_root.join(raw)
                };
                let canonical = fs::canonicalize(&candidate).map_err(|e| {
                    DelegateError::new(
                        DelegateErrorKind::LocalError,
                        format!("attachment '{raw}' cannot be resolved: {e}"),
                    )
                })?;
                if sandbox.is_protected(&canonical) {
                    return Err(DelegateError::new(
                        DelegateErrorKind::LocalError,
                        format!(
                            "refusing to attach protected gateway control file '{}'",
                            strip_verbatim_prefix(&canonical).display()
                        ),
                    ));
                }
                canonical
            };

            let meta = fs::metadata(&canonical).map_err(|e| {
                DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("cannot stat attachment '{raw}': {e}"),
                )
            })?;
            if !meta.is_file() {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("attachment '{raw}' is not a regular file"),
                ));
            }
            if meta.len() > max_bytes {
                let max_mib = max_bytes / (1024 * 1024);
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!(
                        "attachment '{raw}' is {} bytes, exceeding the {max_mib} MiB ({max_bytes} bytes) limit",
                        meta.len()
                    ),
                ));
            }

            resolved_out.push(strip_verbatim_prefix(canonical));
        }

        Ok(resolved_out)
    }
}
