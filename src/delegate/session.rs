use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use crate::cdp::{CdpClient, CdpTarget, open_tab};
use crate::gemini_dom::{DomError, DomSelectors, probe_page};
use crate::local_http::{LocalHttpError, get_json, post_json};
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{McpHeartbeat, TaskRecord, TaskStatus};

use super::{DelegateError, DelegateErrorKind, GEMINI_APP_URL};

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
pub(super) struct HealthResponse {
    pub(super) status: String,
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(default)]
    pub(super) tools: Option<usize>,
    pub(super) delegate: Option<bool>,
    #[serde(default)]
    pub(super) redaction: Option<bool>,
    pub(super) root: Option<String>,
    #[serde(default)]
    pub(super) fs_mode: Option<String>,
    #[serde(default)]
    pub(super) unrestricted_fs: Option<bool>,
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
            if auto_switch_workspace {
                will_switch = true;
                will_switch_to = Some(target_real.clone());
            } else if !allow_cross_root {
                return Err(DelegateError::new(
                    DelegateErrorKind::WorkspaceConflict,
                    format!(
                        "TargetDir '{}' is outside gateway root '{}'. Pass --auto-switch-workspace or --allow-cross-root to override.",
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

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub(super) struct SubmitResponse {
    pub(super) task_id: String,
    pub(super) seq: u64,
    #[serde(default)]
    pub(super) report_path: Option<PathBuf>,
    #[serde(default)]
    pub(super) root: Option<PathBuf>,
    #[serde(default)]
    pub(super) isolation_branch: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct TaskEnvelope {
    pub(super) task: TaskRecord,
    pub(super) mcp_heartbeat: McpHeartbeat,
    pub(super) seq: u64,
    #[serde(default)]
    pub(super) delegate_report: Option<super::DelegateReport>,
    pub(super) ledger_summary: Option<String>,
}

pub(super) struct FinalizeRemoteInput<'a> {
    pub(super) status: TaskStatus,
    pub(super) summary: Option<&'a str>,
    pub(super) changed_files: &'a [String],
    pub(super) verification: Option<&'a str>,
    pub(super) blockers: &'a [String],
    pub(super) questions: &'a [String],
    pub(super) risk_points: &'a [String],
    pub(super) abort_inflight: bool,
    pub(super) approval_card: bool,
}

impl<'a> FinalizeRemoteInput<'a> {
    pub(super) fn new(status: TaskStatus, summary: &'a str) -> Self {
        Self {
            status,
            summary: Some(summary),
            changed_files: &[],
            verification: None,
            blockers: &[],
            questions: &[],
            risk_points: &[],
            abort_inflight: false,
            approval_card: false,
        }
    }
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

pub fn is_fresh_gemini_app_url(url: &str) -> bool {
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

pub(super) fn maybe_update_session_chat_url(
    persist_session: bool,
    workspace_root: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
    candidate_url: &str,
) {
    if !is_specific_gemini_chat_url(candidate_url) || candidate_url == *last_saved_url {
        return;
    }
    session.chat_url = candidate_url.to_owned();
    session.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if persist_session && let Some(root) = workspace_root {
        let _ = save_session(root, session);
    }
    *last_saved_url = candidate_url.to_owned();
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

pub(super) async fn refresh_final_chat_url(
    persist_session: bool,
    cdp: &CdpClient,
    current_url: &mut String,
    workspace_root: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
) {
    if is_specific_gemini_chat_url(current_url) {
        maybe_update_session_chat_url(
            persist_session,
            workspace_root,
            session,
            last_saved_url,
            current_url,
        );
        return;
    }
    if let Ok(Ok(val)) = tokio::time::timeout(
        Duration::from_millis(800),
        cdp.eval_json("location.href || ''"),
    )
    .await
        && let Some(fresh_url) = val.as_str()
        && !fresh_url.is_empty()
        && is_specific_gemini_chat_url(fresh_url)
    {
        *current_url = fresh_url.to_owned();
        maybe_update_session_chat_url(
            persist_session,
            workspace_root,
            session,
            last_saved_url,
            fresh_url,
        );
    }
}

pub(super) async fn select_or_open_tab(
    cdp_port: u16,
    targets: &[CdpTarget],
    session: Option<&DelegateSession>,
    continue_chat: bool,
    selectors: &DomSelectors,
) -> Result<(CdpTarget, bool, bool), String> {
    let pages: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
        .collect();
    if continue_chat {
        if let Some(sess) = session
            && let Some(found) = pages
                .iter()
                .find(|t| t.id == sess.target_id || t.url == sess.chat_url)
        {
            return Ok(((*found).clone(), true, false));
        }
        return Err(
            "no matching previous delegate session tab found for --continue; start a fresh chat with --new-chat".into(),
        );
    }
    // Reuse an already-hydrated idle fresh `/app` landing tab when available to avoid
    // cold-booting heavy Gemini landing pages and piling up orphan tabs.
    for candidate in pages.iter().filter(|t| is_fresh_gemini_app_url(&t.url)) {
        let Some(ws_url) = candidate.web_socket_debugger_url.as_deref() else {
            continue;
        };
        let Ok(cdp) = CdpClient::connect(ws_url, Duration::from_secs(2)).await else {
            continue;
        };
        let Ok(Ok(probe)) =
            tokio::time::timeout(Duration::from_secs(2), probe_page(&cdp, selectors)).await
        else {
            continue;
        };
        let url_ok = probe.url.is_empty() || is_fresh_gemini_app_url(&probe.url);
        if url_ok
            && probe.input_ready
            && probe.reply_count == 0
            && !probe.generating
            && !probe.approval_card_visible
            && !probe.login_redirect
            && !probe.captcha_required
            && !probe.rate_limited
        {
            return Ok(((*candidate).clone(), false, false));
        }
    }
    open_tab(cdp_port, GEMINI_APP_URL, Duration::from_secs(5))
        .await
        .map(|tab| (tab, false, true))
        .map_err(|e| format!("failed to open Gemini tab via CDP: {e}"))
}

pub(super) async fn transition_remote(
    port: u16,
    task_id: &str,
    status: TaskStatus,
    reason: Option<&str>,
) -> Result<(), DelegateError> {
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/state"),
        &json!({
            "status": status,
            "reason": reason,
        }),
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|err| classify_http_error(&err, "failed to transition task state"))
}

pub(super) async fn cancel_remote(
    port: u16,
    task_id: &str,
    abort_inflight: bool,
) -> Result<(), String> {
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/cancel"),
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(super) async fn finalize_remote(
    port: u16,
    task_id: &str,
    input: FinalizeRemoteInput<'_>,
) -> Result<(), String> {
    let mut payload = json!({
        "status": input.status,
        "summary": input.summary,
        "changed_files": input.changed_files,
        "verification": input.verification,
        "blockers": input.blockers,
        "questions": input.questions,
        "risk_points": input.risk_points,
        "abort_inflight": input.abort_inflight,
    });
    if input.approval_card {
        payload["approval_card"] = Value::Bool(true);
    }
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/finalize"),
        &payload,
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn session_path(root: &Path) -> Option<PathBuf> {
    let canonical_root = fs::canonicalize(root)
        .or_else(|_| std::path::absolute(root))
        .ok()?;
    let file = crate::paths::AppPaths::resolve()
        .ok()?
        .workspace_session_path(&canonical_root);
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

pub(super) fn load_session(root: &Path) -> Option<DelegateSession> {
    let path = session_path(root)?;
    load_session_at(&path)
}

pub(super) fn load_session_at(path: &Path) -> Option<DelegateSession> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub(super) fn save_session(root: &Path, session: &DelegateSession) -> Result<(), String> {
    let path = session_path(root).ok_or_else(|| "unsafe session storage path".to_owned())?;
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
