use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(test)]
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use crate::gemini_dom::DomError;
use crate::local_http::{LocalHttpError, get_json, post_json};
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{McpHeartbeat, TaskRecord};

use super::{DelegateError, DelegateErrorKind};

#[derive(Clone, Debug, Default)]
pub(super) struct WebSessionMeta {
    pub(super) ui_mode: Option<String>,
    pub(super) web_model: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct DelegateSession {
    pub(super) target_id: String,
    pub(super) chat_url: String,
    pub(super) mentioned_app: Option<String>,
    #[serde(default)]
    pub(super) ui_mode: Option<String>,
    #[serde(default)]
    pub(super) web_model: Option<String>,
    pub(super) updated_at: String,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub struct HealthResponse {
    pub status: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub tools: Option<usize>,
    pub delegate: Option<bool>,
    #[serde(default)]
    pub redaction: Option<bool>,
    pub root: Option<String>,
    #[serde(default)]
    pub workspaces: Vec<crate::workspace::WorkspaceEntry>,
    #[serde(default)]
    pub fs_mode: Option<String>,
    #[serde(default)]
    pub unrestricted_fs: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
pub struct WorkspacePreflight {
    pub ok: bool,
    pub gateway_root: String,
    pub target_dir: String,
    pub fs_mode: String,
    pub unrestricted_fs: bool,
    pub will_switch: bool,
    pub is_subdir: bool,
}

#[derive(Clone, Debug)]
pub(super) struct WorkspacePreflightPlan {
    pub(super) preflight: WorkspacePreflight,
    pub(super) will_switch_to: Option<PathBuf>,
    pub(super) auto_acceptance_cwd: Option<String>,
}

pub(super) async fn check_gateway_health(port: u16) -> Result<HealthResponse, DelegateError> {
    let health = match get_json::<HealthResponse>(port, "/health", Duration::from_secs(3)).await {
        Ok(h) if h.status == "ok" => h,
        Ok(_) => {
            return Err(DelegateError::new(
                DelegateErrorKind::GatewayUnreachable,
                format!("gateway on port {port} is not healthy"),
            ));
        }
        Err(err) => {
            return Err(DelegateError::new(
                DelegateErrorKind::GatewayUnreachable,
                format!("cannot reach gateway on 127.0.0.1:{port}: {err}"),
            ));
        }
    };
    if !health.delegate.unwrap_or(false) {
        return Err(DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("gateway on port {port} has delegate disabled; restart with --enable-delegate"),
        ));
    }
    Ok(health)
}

pub(super) fn preflight_workspace(
    health: &HealthResponse,
    target_dir: Option<&Path>,
    auto_switch_workspace: bool,
    allow_cross_root: bool,
) -> Result<WorkspacePreflightPlan, DelegateError> {
    let unrestricted_fs = health.unrestricted_fs.unwrap_or(false)
        || health.fs_mode.as_deref() == Some("unrestricted");
    let fs_mode = health.fs_mode.clone().unwrap_or_else(|| {
        if unrestricted_fs {
            "unrestricted"
        } else {
            "sandbox"
        }
        .to_owned()
    });
    let gateway_root_raw = health.root.clone().unwrap_or_default();

    let Some(target) = target_dir else {
        return Ok(WorkspacePreflightPlan {
            preflight: WorkspacePreflight {
                ok: true,
                gateway_root: gateway_root_raw.clone(),
                target_dir: gateway_root_raw,
                fs_mode,
                unrestricted_fs,
                will_switch: false,
                is_subdir: false,
            },
            will_switch_to: None,
            auto_acceptance_cwd: None,
        });
    };

    let target_real = match fs::canonicalize(target) {
        Ok(p) if p.is_dir() => strip_verbatim_prefix(p),
        Ok(p) => {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("--target-dir is not a directory: {}", p.display()),
            ));
        }
        Err(err) => {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("target directory not found ({}): {err}", target.display()),
            ));
        }
    };

    let mut will_switch = false;
    let mut is_subdir = false;
    let mut auto_acceptance_cwd = None;
    let mut will_switch_to = None;

    if !gateway_root_raw.is_empty() {
        let root_path = Path::new(&gateway_root_raw);
        let root_real = fs::canonicalize(root_path)
            .map(strip_verbatim_prefix)
            .unwrap_or_else(|_| strip_verbatim_prefix(root_path));
        is_subdir = target_real != root_real && target_real.starts_with(&root_real);
        let inside = target_real == root_real || is_subdir;
        if is_subdir {
            auto_acceptance_cwd = target_real
                .strip_prefix(&root_real)
                .ok()
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                .filter(|s| !s.is_empty());
        }
        if !inside && !unrestricted_fs {
            let matched_secondary = health
                .workspaces
                .iter()
                .filter_map(|ws| {
                    let ws_path = Path::new(&ws.root);
                    let ws_real = fs::canonicalize(ws_path)
                        .map(strip_verbatim_prefix)
                        .unwrap_or_else(|_| strip_verbatim_prefix(ws_path));
                    (target_real == ws_real || target_real.starts_with(&ws_real))
                        .then_some((ws.name.as_str(), ws_real))
                })
                .max_by_key(|(_, ws_real)| ws_real.components().count());
            if auto_switch_workspace {
                will_switch = true;
                if let Some((_, ws_real)) = matched_secondary {
                    if target_real != ws_real {
                        is_subdir = true;
                        auto_acceptance_cwd = target_real
                            .strip_prefix(&ws_real)
                            .ok()
                            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                            .filter(|s| !s.is_empty());
                    }
                    will_switch_to = Some(ws_real);
                } else {
                    will_switch_to = Some(target_real.clone());
                }
            } else if !allow_cross_root {
                let extra_hint = matched_secondary
                    .map(|(alias, _)| {
                        format!(
                            " (registered as secondary workspace '{alias}'; run `geminix workspace default {alias}` or pass --auto-switch-workspace)"
                        )
                    })
                    .unwrap_or_default();
                return Err(DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    format!(
                        "TargetDir '{}' is outside gateway root '{}'. Pass --auto-switch-workspace or --allow-cross-root to override.{extra_hint}",
                        target_real.display(),
                        root_real.display()
                    ),
                ));
            }
        }
    }

    Ok(WorkspacePreflightPlan {
        preflight: WorkspacePreflight {
            ok: true,
            gateway_root: gateway_root_raw,
            target_dir: target_real.display().to_string(),
            fs_mode,
            unrestricted_fs,
            will_switch,
            is_subdir,
        },
        will_switch_to,
        auto_acceptance_cwd,
    })
}

pub(super) async fn switch_gateway_workspace(
    port: u16,
    target_dir: &Path,
) -> Result<PathBuf, DelegateError> {
    let canonical_target = match fs::canonicalize(target_dir) {
        Ok(p) if p.is_dir() => strip_verbatim_prefix(p),
        Ok(p) => {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("workspace is not a directory: {}", p.display()),
            ));
        }
        Err(err) => {
            return Err(DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("invalid workspace {}: {err}", target_dir.display()),
            ));
        }
    };
    match post_json::<Value>(
        port,
        "/local/workspace",
        &json!({ "root": canonical_target.display().to_string() }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(resp) => Ok(resp
            .get("root")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or(canonical_target)),
        Err(err) => Err(classify_http_error(
            &err,
            &format!(
                "failed to switch workspace to {}",
                canonical_target.display()
            ),
        )),
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct TaskEnvelope {
    pub task: TaskRecord,
    pub mcp_heartbeat: McpHeartbeat,
    pub seq: u64,
    #[serde(default)]
    pub delegate_report: Option<super::DelegateReport>,
    #[serde(default)]
    pub ledger_summary: Option<String>,
    #[serde(default)]
    pub approval_card: Option<crate::gemini_dom::ApprovalCardInfo>,
    #[serde(default)]
    pub can_resume: bool,
    #[serde(default)]
    pub tab_state: Option<super::TabLeaseState>,
}

pub(super) fn classify_http_error(err: &LocalHttpError, context: &str) -> DelegateError {
    match err {
        LocalHttpError::HttpStatus { status: 409, body } => DelegateError::new(
            DelegateErrorKind::WorkspaceConflict,
            format!("{context}: HTTP 409: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 403, body } => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{context}: HTTP 403: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 400, body } => DelegateError::new(
            DelegateErrorKind::LocalError,
            format!("{context}: HTTP 400: {body}"),
        ),
        _ => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{context}: {err}"),
        ),
    }
}

pub(super) fn classify_dom_error(err: DomError) -> DelegateError {
    let kind = match &err {
        DomError::UiModeMismatch { .. }
        | DomError::ModelMismatch { .. }
        | DomError::ModelCandidatesMismatch { .. } => DelegateErrorKind::GateMismatch,
        DomError::Selectors(_) => DelegateErrorKind::LocalError,
        DomError::Cdp(_)
        | DomError::InputNotFound
        | DomError::SendFailed
        | DomError::ApprovalRequired { .. }
        | DomError::AttachmentFailed(_)
        | DomError::ApprovalCardNotFound
        | DomError::ApprovalCardChanged { .. }
        | DomError::ContinuePromptNotFound
        | DomError::StopFailed
        | DomError::PageBusy => DelegateErrorKind::CdpUnavailable,
    };
    DelegateError::new(kind, err.to_string())
}

pub fn is_specific_gemini_chat_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority.split(':').next().unwrap_or("");
    if !host.eq_ignore_ascii_case("gemini.google.com") {
        return false;
    }
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["app", id] => !id.is_empty(),
        ["u", user_idx, "app", id] => {
            !user_idx.is_empty() && user_idx.bytes().all(|b| b.is_ascii_digit()) && !id.is_empty()
        }
        _ => false,
    }
}

pub(super) fn is_fresh_gemini_app_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority.split(':').next().unwrap_or("");
    if !host.eq_ignore_ascii_case("gemini.google.com") {
        return false;
    }
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["app"] => true,
        ["u", user_idx, "app"] => {
            !user_idx.is_empty() && user_idx.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

#[cfg(test)]
pub(super) fn maybe_update_session_chat_url_at(
    persist_session: bool,
    session_file: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
    candidate_url: &str,
) {
    if !is_specific_gemini_chat_url(candidate_url) || candidate_url == *last_saved_url {
        return;
    }
    session.chat_url = candidate_url.to_owned();
    session.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if persist_session && let Some(path) = session_file {
        let _ = save_session_at(path, session);
    }
    *last_saved_url = candidate_url.to_owned();
}

fn session_path_with(paths: Option<&crate::paths::AppPaths>, root: &Path) -> Option<PathBuf> {
    let canonical_root = fs::canonicalize(root)
        .or_else(|_| std::path::absolute(root))
        .ok()?;
    let resolved_paths;
    let paths_ref = match paths {
        Some(p) => p,
        None => {
            resolved_paths = crate::paths::AppPaths::resolve().ok()?;
            &resolved_paths
        }
    };
    let file = paths_ref.workspace_session_path(&canonical_root);
    if let Some(parent) = file.parent()
        && fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink())
    {
        return None;
    }
    if fs::symlink_metadata(&file).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    Some(file)
}

pub(super) fn load_session_with(
    paths: Option<&crate::paths::AppPaths>,
    root: &Path,
) -> Option<DelegateSession> {
    let path = session_path_with(paths, root)?;
    load_session_at(&path)
}

pub(super) fn load_session_at(path: &Path) -> Option<DelegateSession> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub(super) fn save_session_with(
    paths: Option<&crate::paths::AppPaths>,
    root: &Path,
    session: &DelegateSession,
) -> Result<(), String> {
    let path =
        session_path_with(paths, root).ok_or_else(|| "unsafe session storage path".to_owned())?;
    save_session_at(&path, session)
}

pub(super) fn save_session_at(path: &Path, session: &DelegateSession) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| "missing parent".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temp = NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    temp.write_all(&serde_json::to_vec_pretty(session).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(path).map_err(|e| e.error.to_string())?;
    Ok(())
}

pub(super) fn filter_model_candidates_against(
    candidates: &mut Vec<String>,
    cooldowns: &std::collections::BTreeMap<String, u64>,
) -> Result<(), DelegateError> {
    if let Some(retry) = cooldowns.get("*") {
        return Err(rate_limit_error(*retry));
    }
    if candidates.is_empty() {
        return Ok(());
    }
    let mut earliest = None::<u64>;
    candidates.retain(|candidate| {
        if let Some(retry) = model_cooldown_retry(cooldowns, candidate) {
            earliest = Some(earliest.map_or(retry, |prior| prior.min(retry)));
            false
        } else {
            true
        }
    });
    if candidates.is_empty()
        && let Some(retry) = earliest
    {
        return Err(rate_limit_error(retry));
    }
    Ok(())
}

pub(super) fn ensure_model_not_cooling(
    cooldowns: &std::collections::BTreeMap<String, u64>,
    model: &str,
) -> Result<(), DelegateError> {
    model_cooldown_retry(cooldowns, model).map_or(Ok(()), |retry| Err(rate_limit_error(retry)))
}

fn model_cooldown_retry(
    cooldowns: &std::collections::BTreeMap<String, u64>,
    model: &str,
) -> Option<u64> {
    let normalized = crate::runtime_state::normalize_model(model);
    cooldowns
        .iter()
        .filter(|(label, _)| {
            **label == "*"
                || **label == normalized
                || crate::gemini_dom::web_model_matches(Some(label), &normalized)
        })
        .map(|(_, seconds)| *seconds)
        .max()
}

pub(super) fn rate_limit_error(seconds: u64) -> DelegateError {
    let mut error = DelegateError::new(
        DelegateErrorKind::RateLimited,
        format!("Gemini Web model is cooling down; retry after {seconds}s"),
    );
    error.retry_after_sec = Some(seconds);
    error
}
