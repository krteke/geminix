//! Gemini Web DOM adapter layer, decoupled from raw CDP transport.
//! Supports external TOML selector overrides so UI updates need no recompilation.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cdp::{CdpClient, CdpError};
use crate::task_bus::{ReportStatus, result_delimiters};

#[derive(Debug, Error)]
pub enum DomError {
    #[error("CDP error: {0}")]
    Cdp(#[from] CdpError),
    #[error("failed to load selectors TOML: {0}")]
    Selectors(String),
    #[error("Gemini Web input box not found or not ready")]
    InputNotFound,
    #[error("failed to submit prompt in Gemini Web")]
    SendFailed,
    #[error("Gemini Web is showing an Allow/Deny approval card.")]
    ApprovalRequired {
        url: String,
        last_reply_preview: String,
    },
    #[error("failed to enforce Gemini Web UI mode '{expected}' (observed: {observed:?})")]
    UiModeMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error("failed to enforce Gemini Web model '{expected}' (observed: {observed:?})")]
    ModelMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error(
        "failed to select any requested Gemini Web model {requested:?} (available: {available:?}, observed: {observed:?})"
    )]
    ModelCandidatesMismatch {
        requested: Vec<String>,
        available: Vec<String>,
        observed: Option<String>,
    },
    #[error(
        "cannot verify requested Gemini Web model {requested:?}: this layout exposes no current-model label or selectable model options (UI mode: {ui_mode:?}). Task mode alone does not prove the model. Open a layout with a model picker or provide --selectors for visible model controls; no prompt was sent."
    )]
    ModelUnverifiable {
        requested: Vec<String>,
        ui_mode: Option<String>,
    },
    #[error("failed to select Gemini Web @mention: {0}")]
    MentionNotSelected(String),
    #[error("failed to attach files in Gemini Web: {0}")]
    AttachmentFailed(String),
    #[error("Gemini Web approval card was not found")]
    ApprovalCardNotFound,
    #[error(
        "Gemini Web approval card changed before action (expected fingerprint {expected}, observed {observed:?})"
    )]
    ApprovalCardChanged {
        expected: u32,
        observed: Option<u32>,
    },
    #[error("Gemini Web continue prompt was not found")]
    ContinuePromptNotFound,
    #[error("failed to stop Gemini Web generation")]
    StopFailed,
    #[error("Gemini Web tab is busy generating a response")]
    PageBusy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DomPoint {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalButtonInfo {
    pub label: String,
    #[serde(default)]
    pub point: Option<DomPoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalCardInfo {
    pub title: String,
    pub details: String,
    pub fingerprint: u32,
    pub scope: String,
    #[serde(default)]
    pub allow_once: Option<ApprovalButtonInfo>,
    #[serde(default)]
    pub always_allow: Option<ApprovalButtonInfo>,
    #[serde(default)]
    pub deny: Option<ApprovalButtonInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContinuePromptInfo {
    pub label: String,
    pub prompt_text: String,
    pub fingerprint: u32,
    #[serde(default)]
    pub point: Option<DomPoint>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomPhase {
    #[default]
    Unknown,
    Blocked,
    AwaitingApproval,
    ToolRunning,
    Thinking,
    Streaming,
    ContinuePrompt,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AlwaysAllow,
    Deny,
}

fn default_mention_chip() -> Vec<String> {
    vec![
        "[data-at-mention-chip=\"true\"]".into(),
        "[data-chip-raw-text]".into(),
        ".inline-chip-pill".into(),
        ".inline-chip".into(),
        "[contenteditable=\"false\"][data-mention]".into(),
        "[data-mention]".into(),
        "[contenteditable=\"false\"]".into(),
        "[class*=\"mention\"]".into(),
        "[class*=\"chip\"]".into(),
        "[aria-selected=\"true\"]".into(),
    ]
}

fn default_user_turn() -> Vec<String> {
    vec!["user-query".into(), "[data-test-id=\"user-query\"]".into()]
}

fn default_assistant_turn() -> Vec<String> {
    vec![
        "model-response".into(),
        "[data-test-id*=\"model-response\"]".into(),
    ]
}

fn default_continue_button() -> Vec<String> {
    vec![
        "button[data-test-id*=\"continue\"]".into(),
        "button[aria-label*=\"Continue\"]".into(),
        "button[aria-label*=\"继续\"]".into(),
    ]
}

fn default_thinking_indicator() -> Vec<String> {
    vec![
        "model-thoughts [role=\"progressbar\"]".into(),
        "model-thoughts mat-progress-spinner".into(),
        "model-thoughts mat-spinner".into(),
        "model-thoughts[aria-busy=\"true\"]".into(),
        "[data-test-id*=\"thought\"][aria-busy=\"true\"]".into(),
    ]
}

fn default_tool_running_indicator() -> Vec<String> {
    vec![
        "[data-test-id*=\"tool-call\"][aria-busy=\"true\"]".into(),
        "[data-test-id*=\"tool-call\"] mat-progress-spinner".into(),
        "[data-test-id*=\"tool-call\"] [role=\"progressbar\"]".into(),
        "tool-call-card[aria-busy=\"true\"]".into(),
    ]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DomSelectors {
    pub input: Vec<String>,
    pub send_button: Vec<String>,
    pub stop_button: Vec<String>,
    pub assistant_message: Vec<String>,
    pub mention_option: Vec<String>,
    #[serde(default = "default_mention_chip")]
    pub mention_chip: Vec<String>,
    pub approval_button: Vec<String>,
    pub mode_button: Vec<String>,
    pub model_picker: Vec<String>,
    pub model_option: Vec<String>,
    pub upload_button: Vec<String>,
    pub upload_menu_item: Vec<String>,
    pub file_input: Vec<String>,
    pub attachment_preview: Vec<String>,
    #[serde(default = "default_user_turn")]
    pub user_turn: Vec<String>,
    #[serde(default = "default_assistant_turn")]
    pub assistant_turn: Vec<String>,
    #[serde(default = "default_continue_button")]
    pub continue_button: Vec<String>,
    #[serde(default = "default_thinking_indicator")]
    pub thinking_indicator: Vec<String>,
    #[serde(default = "default_tool_running_indicator")]
    pub tool_running_indicator: Vec<String>,
}

impl Default for DomSelectors {
    fn default() -> Self {
        Self {
            input: vec![
                "div.ql-editor[contenteditable=\"true\"]".into(),
                "rich-textarea [contenteditable=\"true\"]".into(),
                "div[role=\"textbox\"][contenteditable=\"true\"]".into(),
            ],
            send_button: vec![
                "button[aria-label*=\"Send\"]".into(),
                "button[aria-label*=\"发送\"]".into(),
                "button[aria-label*=\"提交\"]".into(),
                "button[data-test-id=\"send-button\"]".into(),
                "button.send-button".into(),
            ],
            stop_button: vec![
                "button[aria-label*=\"Stop\"]".into(),
                "button[aria-label*=\"停止\"]".into(),
                "button[data-test-id=\"stop-button\"]".into(),
                "button.stop-button".into(),
            ],
            assistant_message: vec![
                "message-content".into(),
                "[data-test-id=\"message-content\"]".into(),
                ".model-response-text".into(),
                "model-response".into(),
                "[data-test-id*=\"model-response\"]".into(),
            ],
            mention_option: vec![
                ".at-mentions-v2-item".into(),
                ".cdk-overlay-container [role=\"menuitem\"]".into(),
                ".cdk-overlay-container [role=\"option\"]".into(),
                "[role=\"option\"]".into(),
                "[role=\"menuitem\"]".into(),
                "mat-option".into(),
                ".mention-item".into(),
                "gem-menu-item".into(),
            ],
            mention_chip: default_mention_chip(),
            approval_button: vec![
                "button[aria-label*=\"Allow\"]".into(),
                "button[aria-label*=\"允许\"]".into(),
                "button[data-test-id*=\"allow\"]".into(),
            ],
            mode_button: vec![
                "gem-segmented-button button".into(),
                "button[aria-pressed]".into(),
            ],
            model_picker: vec![
                "button[data-test-id=\"bard-mode-menu-button\"]".into(),
                "button[aria-label*=\"mode picker\"]".into(),
            ],
            model_option: vec![
                "[role=\"menuitemradio\"]".into(),
                "gem-menu-item".into(),
                "[data-test-id^=\"bard-mode-option-\"]".into(),
                "[role=\"menuitem\"]".into(),
            ],
            upload_button: vec![
                "button[aria-label*=\"Upload & tools\"]".into(),
                "button[aria-label*=\"Upload\"]".into(),
                "button[aria-label*=\"Add files\"]".into(),
                "button[aria-label*=\"上传\"]".into(),
                "button[aria-label*=\"添加文件\"]".into(),
                "button[data-test-id=\"open-upload-menu-button\"]".into(),
                "button[data-test-id=\"local-images-files-uploader-button\"]".into(),
            ],
            upload_menu_item: vec![
                ".cdk-overlay-container gem-menu-item".into(),
                ".cdk-overlay-container [role=\"menuitem\"]".into(),
                "button[data-test-id=\"local-images-files-uploader-button\"]".into(),
                "gem-menu-item".into(),
                "[role=\"menuitem\"]".into(),
            ],
            file_input: vec![
                "input[type=\"file\"][name=\"Filedata\"]".into(),
                "images-files-uploader input[type=\"file\"]".into(),
                "input[type=\"file\"].hidden-file-input".into(),
                "input[type=\"file\"]".into(),
            ],
            attachment_preview: vec![
                "uploader-file-preview".into(),
                "[data-test-id*=\"file-preview\"]".into(),
                ".file-preview-chip".into(),
                "file-preview".into(),
                "gem-media-attachment".into(),
            ],
            user_turn: default_user_turn(),
            assistant_turn: default_assistant_turn(),
            continue_button: default_continue_button(),
            thinking_indicator: default_thinking_indicator(),
            tool_running_indicator: default_tool_running_indicator(),
        }
    }
}

impl DomSelectors {
    pub fn load_optional(path: Option<&Path>) -> Result<Self, DomError> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let raw = fs::read_to_string(path)
            .map_err(|e| DomError::Selectors(format!("{}: {e}", path.display())))?;
        toml::from_str(&raw).map_err(|e| DomError::Selectors(e.to_string()))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PageProbe {
    pub url: String,
    #[serde(default)]
    pub page_lang: Option<String>,
    #[serde(default)]
    pub ready_state: String,
    pub logged_in: bool,
    pub login_redirect: bool,
    #[serde(default, alias = "captcha_or_rate_limit")]
    pub captcha_required: bool,
    #[serde(default)]
    pub rate_limited: bool,
    pub retry_after_sec: Option<u64>,
    pub input_ready: bool,
    pub send_enabled: bool,
    pub generating: bool,
    #[serde(default)]
    pub connecting_to_app: Option<String>,
    pub approval_card_visible: bool,
    pub reply_count: usize,
    pub last_reply_len: usize,
    #[serde(default)]
    pub last_reply_fingerprint: u32,
    pub last_reply_preview: String,
    #[serde(default)]
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub web_model: Option<String>,
    #[serde(default)]
    pub approval_card: Option<ApprovalCardInfo>,
    #[serde(default)]
    pub continue_prompt: Option<ContinuePromptInfo>,
    #[serde(default)]
    pub thinking: bool,
    #[serde(default)]
    pub tool_running: bool,
    #[serde(default)]
    pub user_turn_count: Option<usize>,
    #[serde(default)]
    pub assistant_turn_count: Option<usize>,
    #[serde(default)]
    pub last_turn_id: Option<String>,
    #[serde(default)]
    pub input_text_len: Option<usize>,
    #[serde(default)]
    pub dom_phase: DomPhase,
}

impl PageProbe {
    pub fn compute_dom_phase(&self) -> DomPhase {
        if self.approval_card.is_some() || self.approval_card_visible {
            DomPhase::AwaitingApproval
        } else if self.login_redirect || self.captcha_required || self.rate_limited {
            DomPhase::Blocked
        } else if self.tool_running {
            DomPhase::ToolRunning
        } else if self.thinking {
            DomPhase::Thinking
        } else if self.generating {
            DomPhase::Streaming
        } else if self.continue_prompt.is_some() {
            DomPhase::ContinuePrompt
        } else if self.input_ready {
            DomPhase::Idle
        } else {
            DomPhase::Unknown
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
}

fn sanitize_approval_card(card: &mut ApprovalCardInfo) {
    let redactor = crate::redact::Redactor::default();
    let redacted_title = redactor.redact(crate::redact::TextKind::Output, &card.title);
    if redacted_title != card.title {
        card.title = truncate_chars(&redacted_title, 160);
    }
    let redacted_details = redactor.redact(crate::redact::TextKind::Output, &card.details);
    if redacted_details != card.details {
        card.details = truncate_chars(&redacted_details, 400);
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct SentinelDone {
    #[serde(default)]
    pub task_id: Option<String>,
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
}

pub fn parse_sentinel(reply_text: &str) -> Option<SentinelDone> {
    let mut fence: Option<&str> = None;
    let mut last_match = None;
    for line in reply_text.lines() {
        let trimmed = line.trim();
        if let Some(open) = fence {
            if trimmed.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if let Some(json_part) = trimmed.strip_prefix("GEMINIX_DONE:")
            && let Ok(parsed) = serde_json::from_str::<SentinelDone>(json_part.trim())
        {
            last_match = Some(parsed);
        }
    }
    last_match
}

pub(crate) fn extract_nonce_result<'a>(reply: &'a str, nonce: &str) -> Option<&'a str> {
    let (open, close) = result_delimiters(nonce);
    let (before, after_open) = reply.split_once(&open)?;
    let (result, after) = after_open.split_once(&close)?;
    let result = result.trim();
    if result.is_empty()
        || before.contains(&close)
        || result.contains(&open)
        || after.contains(&open)
        || after.contains(&close)
    {
        return None;
    }
    Some(result)
}

const VISIBILITY_HELPER: &str = r#"const isVis = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    const s = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none';
};"#;
const PROBE_HELPERS: &str = include_str!("gemini_probe.js");
const MENTION_HELPERS: &str = include_str!("gemini_mention.js");

pub(crate) fn gemini_tab_urls_match(actual: &str, expected: &str) -> bool {
    fn normalize(url: &str) -> Option<(String, String)> {
        let trimmed = url.trim();
        let (scheme, rest) = trimmed.split_once("://")?;
        if rest.is_empty() {
            return None;
        }
        let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let path = path_and_query
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .trim_end_matches('/');
        Some((
            format!(
                "{}://{}",
                scheme.to_ascii_lowercase(),
                authority.to_ascii_lowercase()
            ),
            path.to_owned(),
        ))
    }
    match (normalize(actual), normalize(expected)) {
        (Some(a), Some(e)) => a == e,
        _ => actual.trim() == expected.trim(),
    }
}

impl DomSelectors {
    pub async fn probe_page(&self, cdp: &CdpClient) -> Result<PageProbe, DomError> {
        Ok(probe_page_inner(cdp, self, false).await?.0)
    }

    pub(crate) async fn probe_page_with_reply(
        &self,
        cdp: &CdpClient,
    ) -> Result<(PageProbe, String), DomError> {
        probe_page_inner(cdp, self, true).await
    }

    pub(crate) fn probe_unblocked_page<'a>(
        &self,
        cdp: &'a CdpClient,
    ) -> impl std::future::Future<Output = Result<PageProbe, DomError>> + Send + 'a {
        let selectors = self.clone();
        async move {
            let probe = selectors.probe_page(cdp).await?;
            if probe.approval_card_visible {
                return Err(DomError::ApprovalRequired {
                    url: probe.url,
                    last_reply_preview: probe.last_reply_preview,
                });
            }
            Ok(probe)
        }
    }

    pub fn read_last_reply<'a>(
        &self,
        cdp: &'a CdpClient,
    ) -> impl std::future::Future<Output = Result<String, DomError>> + Send + 'a {
        let sel_json =
            serde_json::to_string(&self.assistant_message).unwrap_or_else(|_| "[]".into());
        let script = format!(
            r#"(() => {{
            {PROBE_HELPERS}
            return readReplyText(collectReplyNodes(document, {sel_json}).at(-1));
        }})()"#
        );
        async move {
            let val = cdp.eval_json(&script).await?;
            Ok(val.as_str().unwrap_or("").to_owned())
        }
    }

    pub fn send_prompt<'a>(
        &self,
        cdp: &'a CdpClient,
        mention: Option<&str>,
        text: &str,
    ) -> impl std::future::Future<Output = Result<(), DomError>> + Send + 'a {
        let selectors = self.clone();
        let mention = mention.map(str::to_owned);
        let text = text.to_owned();
        async move { send_prompt_with_attempts(cdp, &selectors, mention.as_deref(), &text, 2).await }
    }

    pub(crate) fn send_follow_up<'a>(
        &self,
        cdp: &'a CdpClient,
        text: &str,
    ) -> impl std::future::Future<Output = Result<(), DomError>> + Send + 'a {
        let selectors = self.clone();
        let text = text.to_owned();
        async move { send_prompt_with_attempts(cdp, &selectors, None, &text, 1).await }
    }

    pub fn stop_generation<'a>(
        &self,
        cdp: &'a CdpClient,
    ) -> impl std::future::Future<Output = Result<bool, DomError>> + Send + 'a {
        let selectors = self.clone();
        async move {
            let initial = selectors.probe_page(cdp).await?;
            if !initial.generating {
                return Ok(false);
            }
            cdp.bring_to_front().await?;
            for attempt in 0..2 {
                let dom_click = attempt == 1;
                if let Some((x, y)) = locate_stop_button_point(cdp, &selectors, dom_click).await?
                    && !dom_click
                {
                    cdp.mouse_click(x, y).await?;
                }
                let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
                while tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let probe = selectors.probe_page(cdp).await?;
                    if !probe.generating {
                        return Ok(true);
                    }
                }
            }
            if !selectors.probe_page(cdp).await?.generating {
                return Ok(true);
            }
            Err(DomError::StopFailed)
        }
    }

    pub(crate) async fn stop_and_wait_idle(
        &self,
        cdp: &CdpClient,
        expected_url: &str,
        timeout: Duration,
    ) -> Result<PageProbe, DomError> {
        let before = self.probe_unblocked_page(cdp).await?;
        if !gemini_tab_urls_match(&before.url, expected_url) {
            return Err(DomError::StopFailed);
        }
        if !before.generating {
            return Ok(before);
        }
        let stop_sel = serde_json::to_string(&self.stop_button).unwrap_or_else(|_| "[]".into());
        let approval_sel =
            serde_json::to_string(&self.approval_button).unwrap_or_else(|_| "[]".into());
        let expected_url_json = serde_json::to_string(expected_url).expect("URL can be encoded");
        let script = format!(
            r#"(() => {{
                {VISIBILITY_HELPER}
                {PROBE_HELPERS}
                const actual = new URL(location.href);
                const expected = new URL({expected_url_json});
                const path = u => u.pathname.replace(/\/+$/, '');
                if (actual.origin !== expected.origin || path(actual) !== path(expected)) return false;
                if (hasVisibleApprovalCard(document, {approval_sel}, isVis)) return false;
                for (const q of {stop_sel}) {{
                    for (const stopEl of document.querySelectorAll(q)) {{
                        if (isVis(stopEl) && !stopEl.disabled && stopEl.getAttribute('aria-disabled') !== 'true') {{
                            stopEl.click();
                            return true;
                        }}
                    }}
                }}
                return false;
            }})()"#
        );
        let _ = cdp.eval_json(&script).await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let probe = self.probe_unblocked_page(cdp).await?;
            if !gemini_tab_urls_match(&probe.url, expected_url) {
                return Err(DomError::StopFailed);
            }
            if !probe.generating && probe.input_ready {
                return Ok(probe);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(DomError::StopFailed);
            }
        }
    }

    pub async fn clear_input(&self, cdp: &CdpClient) -> Result<(), DomError> {
        focus_input(cdp, self).await?;
        if input_is_empty(cdp, self).await? {
            return Ok(());
        }
        let _ = select_all_input_contents(cdp, self).await?;
        cdp.press_key("Backspace", "Backspace", 8).await?;
        tokio::time::sleep(Duration::from_millis(80)).await;
        if input_is_empty(cdp, self).await? {
            return Ok(());
        }
        let _ = clear_input_exec_command_fallback(cdp, self).await?;
        tokio::time::sleep(Duration::from_millis(80)).await;
        if input_is_empty(cdp, self).await? {
            return Ok(());
        }
        Err(DomError::SendFailed)
    }

    pub fn click_approval_decision<'a>(
        &self,
        cdp: &'a CdpClient,
        decision: ApprovalDecision,
        expected_fingerprint: Option<u32>,
    ) -> impl std::future::Future<Output = Result<ApprovalCardInfo, DomError>> + Send + 'a {
        let selectors = self.clone();
        async move {
            let initial = selectors.probe_page(cdp).await?;
            let Some(card) = initial.approval_card else {
                return Err(DomError::ApprovalCardNotFound);
            };
            if let Some(expected) = expected_fingerprint
                && card.fingerprint != expected
            {
                return Err(DomError::ApprovalCardChanged {
                    expected,
                    observed: Some(card.fingerprint),
                });
            }
            let has_target_button = match decision {
                ApprovalDecision::AllowOnce => card.allow_once.is_some(),
                ApprovalDecision::AlwaysAllow => card.always_allow.is_some(),
                ApprovalDecision::Deny => card.deny.is_some(),
            };
            if !has_target_button {
                return Err(DomError::ApprovalCardNotFound);
            }

            cdp.bring_to_front().await?;
            for attempt in 0..2 {
                let dom_click = attempt == 1;
                if dom_click {
                    let _ = locate_approval_button_point(cdp, &selectors, decision, true).await?;
                } else {
                    let settle_deadline = tokio::time::Instant::now() + Duration::from_millis(800);
                    let point = wait_settled_approval_button_point(
                        cdp,
                        &selectors,
                        decision,
                        settle_deadline,
                    )
                    .await?;
                    if let Some((x, y)) = point {
                        cdp.mouse_click(x, y).await?;
                    } else if let Some(pt) = match decision {
                        ApprovalDecision::AllowOnce => {
                            card.allow_once.as_ref().and_then(|b| b.point.as_ref())
                        }
                        ApprovalDecision::AlwaysAllow => {
                            card.always_allow.as_ref().and_then(|b| b.point.as_ref())
                        }
                        ApprovalDecision::Deny => card.deny.as_ref().and_then(|b| b.point.as_ref()),
                    } && pt.w > 0.0
                        && pt.h > 0.0
                    {
                        cdp.mouse_click(pt.x, pt.y).await?;
                    }
                }
                let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
                while tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let probe = selectors.probe_page(cdp).await?;
                    if probe
                        .approval_card
                        .as_ref()
                        .is_none_or(|current| current.fingerprint != card.fingerprint)
                    {
                        return Ok(card);
                    }
                }
            }
            let final_probe = selectors.probe_page(cdp).await?;
            if final_probe
                .approval_card
                .as_ref()
                .is_none_or(|current| current.fingerprint != card.fingerprint)
            {
                return Ok(card);
            }
            Err(DomError::ApprovalRequired {
                url: final_probe.url,
                last_reply_preview: final_probe.last_reply_preview,
            })
        }
    }

    pub fn click_continue_button<'a>(
        &self,
        cdp: &'a CdpClient,
        expected_fingerprint: Option<u32>,
    ) -> impl std::future::Future<Output = Result<bool, DomError>> + Send + 'a {
        let selectors = self.clone();
        async move {
            let initial = selectors.probe_page(cdp).await?;
            let Some(prompt) = initial.continue_prompt else {
                return Err(DomError::ContinuePromptNotFound);
            };
            if let Some(expected) = expected_fingerprint
                && prompt.fingerprint != expected
            {
                return Err(DomError::ContinuePromptNotFound);
            }

            cdp.bring_to_front().await?;
            for attempt in 0..2 {
                let dom_click = attempt == 1;
                if let Some((x, y)) =
                    locate_continue_button_point(cdp, &selectors, dom_click).await?
                    && !dom_click
                {
                    cdp.mouse_click(x, y).await?;
                } else if !dom_click
                    && let Some(pt) = prompt.point.as_ref()
                    && pt.w > 0.0
                    && pt.h > 0.0
                {
                    cdp.mouse_click(pt.x, pt.y).await?;
                }
                let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
                while tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let probe = selectors.probe_page(cdp).await?;
                    if probe
                        .continue_prompt
                        .as_ref()
                        .is_none_or(|c| c.fingerprint != prompt.fingerprint)
                        || probe.generating
                        || probe.tool_running
                        || probe.thinking
                    {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
    }

    pub async fn ensure_ui_mode(
        &self,
        cdp: &CdpClient,
        expected_mode: &str,
    ) -> Result<String, DomError> {
        let initial = self.probe_unblocked_page(cdp).await?;
        if ui_mode_matches(initial.ui_mode.as_deref(), expected_mode) {
            return Ok(initial.ui_mode.unwrap_or_else(|| expected_mode.to_owned()));
        }
        cdp.bring_to_front().await?;
        for attempt in 0..2 {
            let dom_click = attempt == 1;
            if let Some((x, y)) =
                locate_mode_button_point(cdp, self, expected_mode, dom_click).await?
                && !dom_click
            {
                cdp.mouse_click(x, y).await?;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(1800);
            while tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let probe = self.probe_unblocked_page(cdp).await?;
                if ui_mode_matches(probe.ui_mode.as_deref(), expected_mode) {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    return Ok(probe.ui_mode.unwrap_or_else(|| expected_mode.to_owned()));
                }
            }
        }
        let final_probe = self.probe_unblocked_page(cdp).await?;
        Err(DomError::UiModeMismatch {
            expected: expected_mode.to_owned(),
            observed: final_probe.ui_mode,
        })
    }

    pub async fn ensure_web_model(
        &self,
        cdp: &CdpClient,
        expected_model: &str,
    ) -> Result<String, DomError> {
        self.ensure_web_model_candidates(cdp, &[expected_model.to_owned()])
            .await
            .map_err(|err| match err {
                DomError::ModelCandidatesMismatch { observed, .. } => DomError::ModelMismatch {
                    expected: expected_model.to_owned(),
                    observed,
                },
                other => other,
            })
    }

    pub async fn list_visible_model_option_states(
        &self,
        cdp: &CdpClient,
    ) -> Result<Vec<ModelOptionState>, DomError> {
        let sel_json = serde_json::to_string(&self.model_option).unwrap_or_else(|_| "[]".into());
        let script = format!(
            r#"(() => {{
            {VISIBILITY_HELPER}
            {DISABLED_OPTION_HELPER}
            const out = [];
            const seen = new Set();
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const label = (el.innerText || el.getAttribute('aria-label') || '').trim().replace(/\s+/g, ' ');
                    if (label && !seen.has(label)) {{
                        seen.add(label);
                        out.push({{ label, disabled: isDisabledOption(el) }});
                    }}
                }}
            }}
            return out;
        }})()"#
        );
        let val = cdp.eval_json(&script).await?;
        Ok(val
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        if let Some(s) = v.as_str() {
                            let label = s.trim();
                            (!label.is_empty()).then(|| ModelOptionState {
                                label: label.to_owned(),
                                disabled: false,
                            })
                        } else if let Some(obj) = v.as_object() {
                            let label = obj.get("label")?.as_str()?.trim();
                            if label.is_empty() {
                                return None;
                            }
                            let disabled = obj
                                .get("disabled")
                                .and_then(|d| d.as_bool())
                                .unwrap_or(false);
                            Some(ModelOptionState {
                                label: label.to_owned(),
                                disabled,
                            })
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn list_visible_model_options(
        &self,
        cdp: &CdpClient,
    ) -> Result<Vec<String>, DomError> {
        Ok(self
            .list_visible_model_option_states(cdp)
            .await?
            .into_iter()
            .map(|opt| opt.label)
            .collect())
    }

    pub async fn ensure_web_model_candidates(
        &self,
        cdp: &CdpClient,
        candidates: &[String],
    ) -> Result<String, DomError> {
        let Some(first) = candidates.first() else {
            return Ok(String::new());
        };
        let initial = self.probe_unblocked_page(cdp).await?;
        if web_model_matches(initial.web_model.as_deref(), first) {
            return Ok(initial.web_model.unwrap_or_else(|| first.clone()));
        }
        cdp.bring_to_front().await?;
        let option_states = open_model_picker_options(cdp, self).await?;
        let last_available: Vec<String> = option_states.iter().map(|o| o.label.clone()).collect();
        let matching_candidates = pick_selectable_candidates(candidates, &option_states);
        let mut menu_open = !option_states.is_empty();

        for chosen in matching_candidates {
            let current = self.probe_unblocked_page(cdp).await?;
            if web_model_matches(current.web_model.as_deref(), chosen) {
                if menu_open {
                    let _ = cdp.press_key("Escape", "Escape", 27).await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                return Ok(current.web_model.unwrap_or_else(|| chosen.to_owned()));
            }

            for attempt in 0..2 {
                if !menu_open {
                    let reopened = open_model_picker_options(cdp, self).await?;
                    menu_open = !reopened.is_empty();
                    if !menu_open {
                        continue;
                    }
                }
                let opt_deadline = tokio::time::Instant::now() + Duration::from_millis(2000);
                let point =
                    wait_settled_model_option_point(cdp, self, chosen, opt_deadline).await?;
                if let Some((ox, oy)) = point {
                    cdp.mouse_click(ox, oy).await?;
                    let verify_deadline = tokio::time::Instant::now()
                        + Duration::from_millis(if attempt == 0 { 1500 } else { 2000 });
                    while tokio::time::Instant::now() < verify_deadline {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let probe = self.probe_unblocked_page(cdp).await?;
                        if web_model_matches(probe.web_model.as_deref(), chosen) {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            return Ok(probe.web_model.unwrap_or_else(|| chosen.to_owned()));
                        }
                    }
                }
                let _ = cdp.press_key("Escape", "Escape", 27).await;
                menu_open = false;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        if menu_open {
            let _ = cdp.press_key("Escape", "Escape", 27).await;
        }
        let final_probe = self.probe_unblocked_page(cdp).await?;
        if !last_available.is_empty()
            && let Some(already) = candidates
                .iter()
                .find(|cand| web_model_matches(final_probe.web_model.as_deref(), cand))
        {
            return Ok(final_probe.web_model.unwrap_or_else(|| already.clone()));
        }
        if final_probe.web_model.is_none() && last_available.is_empty() {
            return Err(DomError::ModelUnverifiable {
                requested: candidates.to_vec(),
                ui_mode: final_probe.ui_mode,
            });
        }
        Err(DomError::ModelCandidatesMismatch {
            requested: candidates.to_vec(),
            available: last_available,
            observed: final_probe.web_model,
        })
    }

    pub async fn attach_files(&self, cdp: &CdpClient, files: &[PathBuf]) -> Result<(), DomError> {
        self.attach_files_with_timeout(cdp, files, None).await
    }

    pub async fn attach_files_with_timeout(
        &self,
        cdp: &CdpClient,
        files: &[PathBuf],
        attach_timeout_sec: Option<u64>,
    ) -> Result<(), DomError> {
        if files.is_empty() {
            return Ok(());
        }
        let mut file_strings = Vec::with_capacity(files.len());
        for p in files {
            let stripped = crate::sandbox::strip_verbatim_prefix(p);
            let s = stripped.to_str().ok_or_else(|| {
                DomError::AttachmentFailed(format!(
                    "attachment path is not valid UTF-8: {}",
                    stripped.display()
                ))
            })?;
            file_strings.push(s.to_owned());
        }

        self.probe_unblocked_page(cdp).await?;
        cdp.bring_to_front().await?;
        let baseline_preview_count = probe_attachment_status(cdp, self).await?.preview_count;

        if let Err(e) = cdp
            .call("Page.enable", serde_json::json!({}), Duration::from_secs(3))
            .await
            && e.is_connection_fault()
        {
            return Err(DomError::Cdp(e));
        }
        if let Err(e) = cdp
            .call("DOM.enable", serde_json::json!({}), Duration::from_secs(3))
            .await
            && e.is_connection_fault()
        {
            return Err(DomError::Cdp(e));
        }

        let mut attached = false;
        let mut intercept_error: Option<String> = None;
        let mut events_rx = cdp.subscribe_events();
        match cdp.set_intercept_file_chooser_dialog(true).await {
            Ok(()) => {
                let primary_res: Result<Option<i64>, DomError> = async {
                    let Some((bx, by)) = locate_upload_button_point(cdp, self).await? else {
                        return Ok(None);
                    };
                    cdp.click_point(bx, by).await?;
                    let mut chooser = cdp
                        .wait_for_event(
                            &mut events_rx,
                            "Page.fileChooserOpened",
                            Duration::from_millis(700),
                        )
                        .await
                        .ok();
                    if chooser.is_none() {
                        let menu_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                        let mut clicked_menu = false;
                        while tokio::time::Instant::now() < menu_deadline {
                            if let Some((mx, my)) = locate_upload_menu_item_point(cdp, self).await?
                            {
                                cdp.click_point(mx, my).await?;
                                clicked_menu = true;
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                        if clicked_menu {
                            chooser = cdp
                                .wait_for_event(
                                    &mut events_rx,
                                    "Page.fileChooserOpened",
                                    Duration::from_secs(5),
                                )
                                .await
                                .ok();
                            if chooser.is_none() {
                                let _ = cdp.press_key("Escape", "Escape", 27).await;
                            }
                        } else {
                            let _ = cdp.press_key("Escape", "Escape", 27).await;
                        }
                    }
                    Ok(chooser.and_then(|params| {
                        params
                            .get("backendNodeId")
                            .and_then(serde_json::Value::as_i64)
                    }))
                }
                .await;

                let _ = cdp.set_intercept_file_chooser_dialog(false).await;

                if let Some(backend_node_id) = primary_res? {
                    cdp.set_file_input_files_by_backend_node(backend_node_id, &file_strings)
                        .await
                        .map_err(|e| {
                            DomError::AttachmentFailed(format!(
                                "DOM.setFileInputFiles (backendNodeId={backend_node_id}) failed: {e}"
                            ))
                        })?;
                    attached = true;
                }
            }
            Err(e) if e.is_connection_fault() => {
                return Err(DomError::Cdp(e));
            }
            Err(e) => {
                intercept_error = Some(e.to_string());
            }
        }

        if !attached {
            for sel in &self.file_input {
                if let Some(node_id) = cdp.query_selector_node_id(sel).await? {
                    cdp.set_file_input_files_by_node(node_id, &file_strings)
                        .await
                        .map_err(|e| {
                            DomError::AttachmentFailed(format!(
                                "DOM.setFileInputFiles (nodeId={node_id}) failed: {e}"
                            ))
                        })?;
                    attached = true;
                    break;
                }
            }
        }

        if !attached {
            let msg = if let Some(err) = intercept_error {
                format!(
                    "Page.setInterceptFileChooserDialog(true) failed ({err}) and no fallback file input element was found"
                )
            } else {
                "could not locate Gemini Web upload button, file chooser, or file input element"
                    .into()
            };
            return Err(DomError::AttachmentFailed(msg));
        }

        let timeout_secs =
            attach_timeout_sec.map_or_else(resolve_attach_timeout_secs, |secs| secs.clamp(1, 120));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        let expected_count = baseline_preview_count + files.len();

        loop {
            let status = probe_attachment_status(cdp, self).await?;
            if !status.upload_error.is_empty() {
                return Err(DomError::AttachmentFailed(format!(
                    "Gemini Web rejected attachment: {}",
                    status.upload_error
                )));
            }
            if status.preview_count >= expected_count && !status.loading && status.images_ready {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(DomError::AttachmentFailed(format!(
                    "timed out after {timeout_secs}s waiting for {} attachment preview(s) (baseline={baseline_preview_count}, observed_preview_count={}, loading={}, images_ready={})",
                    files.len(),
                    status.preview_count,
                    status.loading,
                    status.images_ready
                )));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

async fn probe_page_inner(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    include_reply: bool,
) -> Result<(PageProbe, String), DomError> {
    let sel_json = serde_json::to_string(selectors).unwrap_or_else(|_| "{}".into());
    let full_reply = if include_reply { "lastText" } else { "null" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            const sel = {sel_json};
            const firstVis = (list) => {{
                for (const q of list || []) {{
                    for (const n of document.querySelectorAll(q)) {{ if (isVis(n)) return n; }}
                }}
                return null;
            }};
            const allVis = (list) => {{
                for (const q of list || []) {{
                    const nodes = Array.from(document.querySelectorAll(q)).filter(isVis);
                    if (nodes.length > 0) return nodes;
                }}
                return [];
            }};
            const url = location.href || '';
            const lowerUrl = url.toLowerCase();
            const loginRedirect = lowerUrl.includes('accounts.google.com') || lowerUrl.includes('servicelogin');
            const hasCaptchaFrame = !!document.querySelector('iframe[src*="recaptcha"],iframe[src*="hcaptcha"],iframe[src*="challenges.cloudflare.com"]');
            const isSorryUrl = lowerUrl.includes('/sorry/');
            const alertNodes = Array.from(document.querySelectorAll('[role="alert"],[role="dialog"],snack-bar-container,.captcha-container'))
                .filter(n => isVis(n) && !n.closest('model-response,message-content,user-query'));
            const alertText = alertNodes.map(n => (n.innerText || '').toLowerCase()).join(' ');
            const captcha = isSorryUrl || hasCaptchaFrame || /unusual traffic|verify (?:that )?you are human|人机验证/.test(alertText);
            const rateLimited = /too many requests|rate[- ]limit|usage limit|reached (?:your|the) .*limit|limit for .* reached|请求过于频繁|超出.{{0,12}}(?:限额|限制)|达到.{{0,12}}(?:上限|限额)/.test(alertText);
            let retryAfter = 0;
            if (rateLimited) {{
                const timing = alertText.match(/(?:try again in|retry (?:in|after)|wait|请等待|后重试)\s*(.*)/)?.[1] || alertText;
                for (const match of timing.matchAll(/(\d+)\s*(hours?|hrs?|h\b|minutes?|mins?|m\b|seconds?|secs?|s\b|小时|分钟|分|秒)/g)) {{
                    const unit = match[2];
                    retryAfter += Number(match[1]) * (/^h|小时/.test(unit) ? 3600 : /^m|分/.test(unit) ? 60 : 1);
                }}
                if (!retryAfter) {{
                    const clock = timing.match(/\b(\d+):(\d\d)(?::(\d\d))?\b/);
                    if (clock) retryAfter = clock[3]
                        ? Number(clock[1]) * 3600 + Number(clock[2]) * 60 + Number(clock[3])
                        : Number(clock[1]) * 60 + Number(clock[2]);
                }}
            }}
            const input = firstVis(sel.input);
            const sendBtn = firstVis(sel.send_button);
            const sendEnabled = !!(sendBtn && !sendBtn.disabled && sendBtn.getAttribute('aria-disabled') !== 'true');
            const stopBtn = firstVis(sel.stop_button);
            const connectingToApp = stopBtn ? detectConnectingApp(document, isVis) : null;
            const approvalCard = inspectApprovalCard(document, sel.approval_button || [], isVis);
            const approvalVisible = approvalCard !== null;
            const continuePrompt = inspectContinuePrompt(document, sel.continue_button || [], isVis);
            const thinking = isThinkingVisible(document, sel.thinking_indicator || [], isVis, !!stopBtn);
            const toolRunning = isToolRunningVisible(document, sel.tool_running_indicator || [], isVis);
            const replies = collectReplyNodes(document, sel.assistant_message);
            const userTurns = allVis(sel.user_turn);
            const assistantTurns = allVis(sel.assistant_turn);
            const lastTurnEl = assistantTurns.length > 0
                ? assistantTurns[assistantTurns.length - 1]
                : (replies.length > 0 ? replies[replies.length - 1] : null);
            const lastTurnId = (() => {{
                if (!lastTurnEl) return null;
                const raw = lastTurnEl.getAttribute?.('data-turn-id')
                    || lastTurnEl.getAttribute?.('data-response-id')
                    || lastTurnEl.getAttribute?.('data-message-id')
                    || lastTurnEl.id
                    || '';
                const trimmed = String(raw).trim();
                return trimmed.length > 0 ? trimmed : null;
            }})();
            const inputTextLen = input ? (input.innerText || '').trim().length : null;
            const lastText = readReplyText(replies.at(-1));
            const trimmedText = lastText.trim();
            const modeControls = findModeControls(sel.mode_button, input);
            const activeMode = modeControls.find(control => control.active
                && (control.sameInputRegion || control.sameMain || control.fallbackPair));
            const uiMode = activeMode ? activeMode.mode : null;
            const webModel = currentWebModel(document, sel.model_picker, sel.model_option, isVis);
            const domPhase = approvalCard ? 'awaiting_approval'
                : (loginRedirect || captcha || rateLimited) ? 'blocked'
                : toolRunning ? 'tool_running'
                : thinking ? 'thinking'
                : !!stopBtn ? 'streaming'
                : continuePrompt ? 'continue_prompt'
                : !!input ? 'idle'
                : 'unknown';
            return {{
                url,
                page_lang: (() => {{ const l = document.documentElement && document.documentElement.lang ? String(document.documentElement.lang).trim() : ''; return l.length > 0 ? l : null; }})(),
                ready_state: document.readyState || '',
                logged_in: !loginRedirect && !!input,
                login_redirect: loginRedirect,
                captcha_required: captcha,
                rate_limited: rateLimited,
                retry_after_sec: rateLimited && retryAfter > 0 ? Math.min(86400, retryAfter) : null,
                input_ready: !!input,
                send_enabled: sendEnabled,
                generating: !!stopBtn,
                connecting_to_app: connectingToApp,
                approval_card_visible: approvalVisible,
                reply_count: replies.length,
                last_reply_len: trimmedText.length,
                last_reply_fingerprint: replyFingerprint(lastText),
                last_reply_preview: trimmedText.slice(-240),
                last_reply: {full_reply},
                ui_mode: uiMode,
                web_model: webModel,
                approval_card: approvalCard,
                continue_prompt: continuePrompt,
                thinking,
                tool_running: toolRunning,
                user_turn_count: userTurns.length,
                assistant_turn_count: assistantTurns.length,
                last_turn_id: lastTurnId,
                input_text_len: inputTextLen,
                dom_phase: domPhase,
            }};
        }})()"#
    );
    let mut val = cdp.eval_json(&script).await?;
    let reply = match val.get_mut("last_reply").map(serde_json::Value::take) {
        Some(serde_json::Value::String(reply)) => reply,
        _ => String::new(),
    };
    let mut probe: PageProbe = serde_json::from_value(val)
        .map_err(|err| CdpError::Protocol(format!("invalid page probe response: {err}")))?;
    if let Some(card) = probe.approval_card.as_mut() {
        sanitize_approval_card(card);
        probe.approval_card_visible = true;
    }
    if let Some(prompt) = probe.continue_prompt.as_mut() {
        let redactor = crate::redact::Redactor::default();
        let redacted = redactor.redact(crate::redact::TextKind::Output, &prompt.prompt_text);
        if redacted != prompt.prompt_text {
            prompt.prompt_text = truncate_chars(&redacted, 300);
        }
    }
    probe.dom_phase = probe.compute_dom_phase();
    Ok((probe, reply))
}

async fn fill_prompt_input(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
) -> Result<(), DomError> {
    focus_input(cdp, selectors).await?;

    if let Some(app_name) = mention.filter(|m| !m.trim().is_empty()) {
        let app_name = app_name.trim().trim_start_matches('@');
        if app_name.is_empty() {
            return Err(DomError::MentionNotSelected(format_mention_failure(
                app_name,
                "invalid_app_name",
                &[],
            )));
        }
        collapse_caret_to_end(cdp, selectors).await?;
        cdp.insert_text("@").await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        collapse_caret_to_end(cdp, selectors).await?;
        cdp.insert_text(app_name).await?;

        let mut clicked = false;
        let mut auto_chipped = false;
        let mut menu_seen = false;
        let mut last_candidates: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            match find_mention_option(cdp, selectors, app_name, false).await? {
                MentionOptionLookup::MockConfirmed => {
                    clicked = true;
                    break;
                }
                MentionOptionLookup::Found { point, candidates } => {
                    menu_seen = true;
                    if !candidates.is_empty() {
                        last_candidates = candidates;
                    }
                    if let Some((x, y)) = point {
                        cdp.mouse_click(x, y).await?;
                    } else {
                        let _ = find_mention_option(cdp, selectors, app_name, true).await?;
                    }
                    clicked = true;
                    break;
                }
                MentionOptionLookup::NotFound {
                    menu_visible,
                    candidates,
                } => {
                    menu_seen |= menu_visible;
                    if !candidates.is_empty() {
                        last_candidates = candidates;
                    }
                    // Gemini Web can auto-convert an exact @mention into a real inline chip
                    // on cold start or fast insertion without opening the Connectors popup.
                    if !menu_visible && mention_selected(cdp, selectors, app_name).await? {
                        auto_chipped = true;
                        clicked = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if !clicked {
            // Never press Enter here: submitting an incomplete @mention sends a stray chat turn.
            let _ = cdp.press_key("Escape", "Escape", 27).await;
            let stage = if menu_seen {
                "option_not_found"
            } else {
                "menu_not_found"
            };
            let detail = format_mention_failure(app_name, stage, &last_candidates);
            let message = if stage == "menu_not_found" {
                format!(
                    "{detail}; verify @{app_name} is enabled in Gemini Developer Mode, or activate it once manually and retry with --continue"
                )
            } else {
                detail
            };
            return Err(DomError::MentionNotSelected(message));
        }

        let confirm_start = tokio::time::Instant::now();
        let confirm_deadline = confirm_start + Duration::from_millis(2500);
        let mut tried_dom_fallback = auto_chipped;
        while !mention_selected(cdp, selectors, app_name).await? {
            if tokio::time::Instant::now() >= confirm_deadline {
                let _ = cdp.press_key("Escape", "Escape", 27).await;
                return Err(DomError::MentionNotSelected(format_mention_failure(
                    app_name,
                    "chip_not_confirmed",
                    &last_candidates,
                )));
            }
            if !tried_dom_fallback && confirm_start.elapsed() >= Duration::from_millis(1200) {
                tried_dom_fallback = true;
                let _ = find_mention_option(cdp, selectors, app_name, true).await?;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        cdp.insert_text(" ").await?;
    }

    // Insert prompt text in UTF-8-safe chunks via CDP Input.insertText so Quill/Angular updates.
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + 2048).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        cdp.insert_text(&text[start..end]).await?;
        start = end;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(())
}

fn send_progressed(after: &PageProbe, before_user_turns: usize, before_replies: usize) -> bool {
    after.user_turn_count.is_some_and(|n| n > before_user_turns)
        || after.generating
        || after.tool_running
        || after.thinking
        || after.reply_count > before_replies
}

async fn send_prompt_with_attempts(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
    attempts: usize,
) -> Result<(), DomError> {
    let pre_probe = selectors.probe_unblocked_page(cdp).await?;
    if pre_probe.generating {
        return Err(DomError::PageBusy);
    }
    let before_user_turns = pre_probe.user_turn_count;
    let before_replies = pre_probe.reply_count;

    cdp.bring_to_front().await?;
    if pre_probe.input_text_len.is_some_and(|len| len > 0) {
        selectors.clear_input(cdp).await?;
    }
    fill_prompt_input(cdp, selectors, mention, text).await?;

    for attempt in 0..attempts {
        let pre_click = selectors.probe_unblocked_page(cdp).await?;
        if let Some(before) = before_user_turns
            && send_progressed(&pre_click, before, before_replies)
        {
            return Ok(());
        }
        let clicked = click_send_button(cdp, selectors).await?;
        if !clicked {
            cdp.press_key("Enter", "Enter", 13).await?;
        }
        // Poll up to 3s for send confirmation.
        let confirm_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut empty_without_progress_streak: u8 = 0;
        let mut input_wiped = false;
        while tokio::time::Instant::now() < confirm_deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            // A lost observation leaves the first submit ambiguous. Propagate it
            // before the normal no-acknowledgement retry can submit again.
            let after = selectors.probe_unblocked_page(cdp).await?;
            if let Some(before) = before_user_turns {
                if send_progressed(&after, before, before_replies) {
                    return Ok(());
                }
                if input_is_empty(cdp, selectors).await? {
                    empty_without_progress_streak = empty_without_progress_streak.saturating_add(1);
                    if empty_without_progress_streak >= 2 {
                        input_wiped = true;
                        break;
                    }
                } else {
                    empty_without_progress_streak = 0;
                }
            } else if after.generating || input_is_empty(cdp, selectors).await? {
                return Ok(());
            }
        }
        if attempt + 1 < attempts {
            if let Some(before) = before_user_turns {
                if input_wiped || input_is_empty(cdp, selectors).await? {
                    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                    while tokio::time::Instant::now() < ready_deadline {
                        let p = selectors.probe_unblocked_page(cdp).await?;
                        if send_progressed(&p, before, before_replies) {
                            return Ok(());
                        }
                        if p.input_ready {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    selectors.clear_input(cdp).await?;
                    fill_prompt_input(cdp, selectors, mention, text).await?;
                } else {
                    focus_input(cdp, selectors).await?;
                }
            } else {
                focus_input(cdp, selectors).await?;
            }
        }
    }
    Err(DomError::SendFailed)
}

async fn locate_stop_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.stop_button).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const stopAction = true;
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b) || b.disabled || b.getAttribute('aria-disabled') === 'true') continue;
                    if (typeof b.scrollIntoView === 'function') b.scrollIntoView({{ block: 'center', inline: 'center' }});
                    const r = b.getBoundingClientRect();
                    if ({click_flag}) b.click();
                    return {{ stopAction, x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn select_all_input_contents(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const clearInputSelectAll = true;
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    el.focus();
                    const sel = window.getSelection ? window.getSelection() : null;
                    if (sel && document.createRange) {{
                        const range = document.createRange();
                        range.selectNodeContents(el);
                        sel.removeAllRanges();
                        sel.addRange(range);
                    }}
                    return clearInputSelectAll;
                }}
            }}
            return false;
        }})()"#
    );
    Ok(cdp.eval_json(&script).await?.as_bool().unwrap_or(false))
}

async fn clear_input_exec_command_fallback(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const clearInputFallback = true;
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    el.focus();
                    try {{
                        document.execCommand('selectAll', false);
                        document.execCommand('delete', false);
                    }} catch (_) {{}}
                    if ((el.innerText || '').trim().length > 0) {{
                        el.innerText = '';
                    }}
                    try {{
                        el.dispatchEvent(new InputEvent('input', {{ bubbles: true, inputType: 'deleteContentBackward' }}));
                    }} catch (_) {{
                        el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                    }}
                    return clearInputFallback;
                }}
            }}
            return false;
        }})()"#
    );
    Ok(cdp.eval_json(&script).await?.as_bool().unwrap_or(false))
}

async fn locate_approval_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    decision: ApprovalDecision,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json =
        serde_json::to_string(&selectors.approval_button).unwrap_or_else(|_| "[]".into());
    let decision_key = match decision {
        ApprovalDecision::AllowOnce => "allow_once",
        ApprovalDecision::AlwaysAllow => "always_allow",
        ApprovalDecision::Deny => "deny",
    };
    let decision_json =
        serde_json::to_string(decision_key).unwrap_or_else(|_| "\"allow_once\"".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            const approvalActionDecision = {decision_json};
            const card = inspectApprovalCard(document, {sel_json}, isVis);
            if (!card || !card[approvalActionDecision]) return null;
            const targetLabel = normalizeControlLabel(card[approvalActionDecision].label);
            const controls = 'button,[role="button"]';
            const hidden = '[hidden],[aria-hidden="true"],[inert]';
            const disabled = '[disabled],[aria-disabled="true"]';
            const inlineCards = 'remy-confirmation-card-v2,gem-banner.remy-confirmation-card-v2';
            const prose = 'message-content,.model-response-text,[data-test-id="message-content"],user-query';
            const {{ latestResponse }} = latestVisibleModelResponse(document, isVis);
            const visible = el => !!el && isVis(el) && !el.closest(hidden)
                && (!el.closest(prose) || (!!el.closest(inlineCards) && !el.closest('user-query')))
                && !el.closest('user-query')
                && (!el.closest('model-response') || el.closest('model-response') === latestResponse);
            const matches = Array.from(document.querySelectorAll(controls)).filter(el => {{
                if (!visible(el) || el.disabled || el.closest(disabled)) return false;
                const labels = [el.innerText, el.getAttribute?.('aria-label')].map(normalizeControlLabel);
                return labels.includes(targetLabel);
            }});
            const btn = matches.length > 0 ? matches[matches.length - 1] : null;
            if (!btn) return card[approvalActionDecision].point || null;
            if (typeof btn.scrollIntoView === 'function') btn.scrollIntoView({{ block: 'center', inline: 'center' }});
            const pt = elementPoint(btn);
            if ({click_flag}) btn.click();
            return pt;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn wait_settled_approval_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    decision: ApprovalDecision,
    deadline: tokio::time::Instant,
) -> Result<Option<(f64, f64)>, DomError> {
    let mut prev: Option<(f64, f64)> = None;
    while tokio::time::Instant::now() < deadline {
        if let Some((x, y)) = locate_approval_button_point(cdp, selectors, decision, false).await? {
            if let Some((px, py)) = prev
                && (x - px).abs() <= 2.0
                && (y - py).abs() <= 2.0
            {
                return Ok(Some((x, y)));
            }
            prev = Some((x, y));
            tokio::time::sleep(Duration::from_millis(60)).await;
        } else {
            return Ok(None);
        }
    }
    Ok(prev)
}

async fn locate_continue_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json =
        serde_json::to_string(&selectors.continue_button).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            const continueAction = true;
            const prompt = inspectContinuePrompt(document, {sel_json}, isVis);
            if (!prompt) return null;
            const targetLabel = normalizeControlLabel(prompt.label);
            const controls = 'button,[role="button"]';
            const hidden = '[hidden],[aria-hidden="true"],[inert]';
            const disabled = '[disabled],[aria-disabled="true"]';
            const {{ latestResponse }} = latestVisibleModelResponse(document, isVis);
            const matches = Array.from(document.querySelectorAll(controls)).filter(el => {{
                if (!isVis(el) || el.closest(hidden) || el.disabled || el.closest(disabled)) return false;
                if (el.closest('user-query')) return false;
                const owner = el.closest('model-response');
                if (owner && owner !== latestResponse) return false;
                const labels = [el.innerText, el.getAttribute?.('aria-label')].map(normalizeControlLabel);
                return labels.includes(targetLabel);
            }});
            const btn = matches.length > 0 ? matches[matches.length - 1] : null;
            if (!btn) return prompt.point || null;
            if (typeof btn.scrollIntoView === 'function') btn.scrollIntoView({{ block: 'center', inline: 'center' }});
            const pt = elementPoint(btn);
            if ({click_flag}) btn.click();
            return pt ? {{ continueAction, ...pt }} : null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn focus_input(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) {{ el.focus(); el.click(); return true; }}
                }}
            }}
            return false;
        }})()"#
    );
    let ok = cdp.eval_json(&script).await?.as_bool().unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(DomError::InputNotFound)
    }
}

async fn collapse_caret_to_end(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) {{
                        el.focus();
                        const sel = window.getSelection && window.getSelection();
                        if (sel && document.createRange) {{
                            const range = document.createRange();
                            range.selectNodeContents(el);
                            range.collapse(false);
                            sel.removeAllRanges();
                            sel.addRange(range);
                        }}
                        return true;
                    }}
                }}
            }}
            return false;
        }})()"#
    );
    let _ = cdp.eval_json(&script).await?;
    Ok(())
}

enum MentionOptionLookup {
    MockConfirmed,
    Found {
        point: Option<(f64, f64)>,
        candidates: Vec<String>,
    },
    NotFound {
        menu_visible: bool,
        candidates: Vec<String>,
    },
}

fn sanitize_candidate_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}') && !c.is_control())
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(60).collect()
}

fn format_mention_failure(app_name: &str, stage: &str, candidates: &[String]) -> String {
    let sanitized: Vec<String> = candidates
        .iter()
        .map(|c| sanitize_candidate_label(c))
        .filter(|c| !c.is_empty())
        .take(5)
        .collect();
    if sanitized.is_empty() {
        format!("{app_name} (stage={stage})")
    } else {
        format!(
            "{app_name} (stage={stage}, candidates=[{}])",
            sanitized.join(", ")
        )
    }
}

async fn find_mention_option(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    app_name: &str,
    dom_click: bool,
) -> Result<MentionOptionLookup, DomError> {
    let sel_json = serde_json::to_string(&selectors.mention_option).unwrap_or_else(|_| "[]".into());
    let target_json =
        serde_json::to_string(&app_name.to_ascii_lowercase()).unwrap_or_else(|_| "\"\"".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {MENTION_HELPERS}
            const res = findMentionOption({sel_json}, {target_json});
            if (res && res.found && res.el) {{
                if (typeof res.el.scrollIntoView === 'function') {{
                    res.el.scrollIntoView({{ block: 'center', inline: 'center' }});
                }}
                if ({click_flag}) res.el.click();
            }}
            if (!res || typeof res !== 'object') return res;
            const {{ el: _el, ...serializable }} = res;
            return serializable;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    if let Some(flag) = val.as_bool() {
        return Ok(if flag {
            MentionOptionLookup::MockConfirmed
        } else {
            MentionOptionLookup::NotFound {
                menu_visible: false,
                candidates: Vec::new(),
            }
        });
    }
    let candidates: Vec<String> = val
        .get("candidates")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(sanitize_candidate_label))
                .filter(|s| !s.is_empty())
                .take(5)
                .collect()
        })
        .unwrap_or_default();
    if val.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Ok(MentionOptionLookup::Found {
            point: extract_point(&val),
            candidates,
        });
    }
    let menu_visible = val
        .get("menuVisible")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(MentionOptionLookup::NotFound {
        menu_visible,
        candidates,
    })
}

async fn mention_selected(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    app_name: &str,
) -> Result<bool, DomError> {
    let inputs = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let chips = serde_json::to_string(&selectors.mention_chip).unwrap_or_else(|_| "[]".into());
    let target = serde_json::to_string(&app_name.to_lowercase()).unwrap_or_else(|_| "\"\"".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {MENTION_HELPERS}
            return isMentionChipSelected({inputs}, {chips}, {target});
        }})()"#
    );
    Ok(cdp.eval_json(&script).await?.as_bool().unwrap_or(false))
}

async fn click_send_button(cdp: &CdpClient, selectors: &DomSelectors) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.send_button).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const btn of document.querySelectorAll(q)) {{
                    if (isVis(btn) && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true') {{
                        btn.click();
                        return true;
                    }}
                }}
            }}
            return false;
        }})()"#
    );
    cdp.eval_json(&script)
        .await?
        .as_bool()
        .ok_or_else(|| CdpError::Protocol("invalid send button response".into()).into())
}

async fn input_is_empty(cdp: &CdpClient, selectors: &DomSelectors) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) return (el.innerText || '').trim().length === 0;
                }}
            }}
            return false;
        }})()"#
    );
    cdp.eval_json(&script)
        .await?
        .as_bool()
        .ok_or_else(|| CdpError::Protocol("invalid input confirmation response".into()).into())
}

fn normalized_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

pub fn ui_mode_matches(observed: Option<&str>, expected: &str) -> bool {
    let exp = expected.trim();
    if exp.is_empty() {
        return true;
    }
    observed.is_some_and(|obs| obs.trim().eq_ignore_ascii_case(exp))
}

pub fn web_model_matches(observed: Option<&str>, expected: &str) -> bool {
    let exp_tokens = normalized_tokens(expected);
    if exp_tokens.is_empty() {
        return true;
    }
    let Some(obs) = observed else {
        return false;
    };
    let obs_tokens = normalized_tokens(obs);
    exp_tokens
        .iter()
        .all(|needle| obs_tokens.iter().any(|hay| hay == needle))
}

async fn locate_mode_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_mode: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.mode_button).unwrap_or_else(|_| "[]".into());
    let target_json = serde_json::to_string(&expected_mode.trim().to_ascii_lowercase())
        .unwrap_or_else(|_| "\"\"".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            const target = {target_json};
            const input = document.querySelector('div[role="textbox"][contenteditable="true"],rich-textarea [contenteditable="true"],div.ql-editor[contenteditable="true"]');
            const candidate = findModeControls({sel_json}, input).find(control => control.mode === target
                && (control.sameInputRegion || control.sameMain || control.fallbackPair));
            if (!candidate) return null;
            const b = candidate.el;
            if (typeof b.scrollIntoView === 'function') b.scrollIntoView({{ block: 'center', inline: 'center' }});
            const r = b.getBoundingClientRect();
            if ({click_flag}) b.click();
            return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn locate_model_picker_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_picker).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b)) continue;
                    const r = b.getBoundingClientRect();
                    if ({click_flag}) b.click();
                    return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

const DISABLED_OPTION_HELPER: &str = r#"const isDisabledOption = (el) => {
    if (!el) return true;
    if (el.disabled === true || el.hasAttribute('disabled')) return true;
    if (el.getAttribute('aria-disabled') === 'true') return true;
    if (el.classList && (el.classList.contains('mat-mdc-menu-item-disabled') || el.classList.contains('disabled'))) return true;
    if (el.closest && el.closest('[hidden], [aria-hidden="true"], [inert]')) return true;
    const inner = el.querySelector ? el.querySelector('button, [role="menuitemradio"], [role="menuitem"]') : null;
    if (inner) {
        if (inner.disabled === true || inner.hasAttribute('disabled')) return true;
        if (inner.getAttribute('aria-disabled') === 'true') return true;
        if (inner.classList && (inner.classList.contains('mat-mdc-menu-item-disabled') || inner.classList.contains('disabled'))) return true;
    }
    return false;
};"#;

async fn locate_model_option_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_option).unwrap_or_else(|_| "[]".into());
    let tokens_json =
        serde_json::to_string(&normalized_tokens(expected_model)).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {DISABLED_OPTION_HELPER}
            const needles = {tokens_json};
            if (!needles.length) return null;
            const tokenize = (s) => (s || '').toLowerCase().split(/[^\p{{L}}\p{{N}}]+/u).filter(Boolean);
            const visOptions = [];
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el) || isDisabledOption(el)) continue;
                    const st = getComputedStyle(el);
                    if (st.opacity === '0' || st.pointerEvents === 'none') continue;
                    const toks = tokenize(el.innerText || el.getAttribute('aria-label') || '');
                    visOptions.push({{ el, toks }});
                }}
            }}
            const exact = visOptions.find(({{ toks }}) => toks.length === needles.length && needles.every((n, i) => toks[i] === n));
            const matched = exact || visOptions.find(({{ toks }}) => needles.every(n => toks.includes(n)));
            if (matched) {{
                if (typeof matched.el.scrollIntoView === 'function') {{
                    matched.el.scrollIntoView({{ block: 'center', inline: 'center' }});
                }}
                const r = matched.el.getBoundingClientRect();
                if ({click_flag}) matched.el.click();
                return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

fn extract_point(val: &serde_json::Value) -> Option<(f64, f64)> {
    let obj = val.as_object()?;
    let x = obj.get("x")?.as_f64()?;
    let y = obj.get("y")?.as_f64()?;
    let w = obj.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let h = obj.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if w > 0.0 && h > 0.0 {
        Some((x, y))
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOptionState {
    pub label: String,
    pub disabled: bool,
}

pub fn pick_matching_candidates<'a>(
    candidates: &'a [String],
    available_options: &[String],
) -> Vec<&'a str> {
    candidates
        .iter()
        .filter_map(|cand| {
            available_options
                .iter()
                .any(|opt| web_model_matches(Some(opt.as_str()), cand))
                .then_some(cand.as_str())
        })
        .collect()
}

pub fn pick_matching_candidate<'a>(
    candidates: &'a [String],
    available_options: &[String],
) -> Option<&'a str> {
    pick_matching_candidates(candidates, available_options)
        .into_iter()
        .next()
}

pub fn pick_selectable_candidates<'a>(
    candidates: &'a [String],
    options: &[ModelOptionState],
) -> Vec<&'a str> {
    let selectable: Vec<String> = options
        .iter()
        .filter(|opt| !opt.disabled)
        .map(|opt| opt.label.clone())
        .collect();
    pick_matching_candidates(candidates, &selectable)
}

async fn open_model_picker_options(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<ModelOptionState>, DomError> {
    let existing = selectors.list_visible_model_option_states(cdp).await?;
    if !existing.is_empty() {
        return Ok(existing);
    }
    for attempt in 0..2 {
        let dom_click = attempt == 1;
        if let Some((px, py)) = locate_model_picker_point(cdp, selectors, dom_click).await?
            && !dom_click
        {
            cdp.mouse_click(px, py).await?;
        }
        let opt_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
        while tokio::time::Instant::now() < opt_deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let states = selectors.list_visible_model_option_states(cdp).await?;
            if !states.is_empty() {
                return Ok(states);
            }
        }
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(Vec::new())
}

async fn wait_settled_model_option_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
    deadline: tokio::time::Instant,
) -> Result<Option<(f64, f64)>, DomError> {
    let mut prev: Option<(f64, f64)> = None;
    while tokio::time::Instant::now() < deadline {
        if let Some((x, y)) =
            locate_model_option_point(cdp, selectors, expected_model, false).await?
        {
            if let Some((px, py)) = prev
                && (x - px).abs() <= 2.0
                && (y - py).abs() <= 2.0
            {
                return Ok(Some((x, y)));
            }
            prev = Some((x, y));
            tokio::time::sleep(Duration::from_millis(80)).await;
        } else {
            prev = None;
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }
    Ok(None)
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AttachmentStatus {
    #[serde(default)]
    preview_count: usize,
    #[serde(default)]
    loading: bool,
    #[serde(default)]
    images_ready: bool,
    #[serde(default)]
    upload_error: String,
}

fn resolve_attach_timeout_secs() -> u64 {
    std::env::var("GEMINIX_ATTACH_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30)
        .clamp(1, 120)
}

async fn locate_upload_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.upload_button).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b)) continue;
                    const r = b.getBoundingClientRect();
                    if (r.width > 10 && r.height > 10) {{
                        return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                    }}
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn locate_upload_menu_item_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json =
        serde_json::to_string(&selectors.upload_menu_item).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const isLocalUpload = (el) => {{
                if ((el.getAttribute('data-test-id') || '') === 'local-images-files-uploader-button') return true;
                const text = ((el.innerText || '') + ' ' + (el.getAttribute('aria-label') || '')).toLowerCase();
                if (text.includes('upload files') || text.includes('upload file') || text.includes('from computer') || text.includes('上传文件') || text.includes('从电脑上传')) {{
                    return true;
                }}
                if (text.includes('上传') && !text.includes('drive') && !text.includes('云端硬盘') && !text.includes('more uploads') && !text.includes('github') && !text.includes('code')) {{
                    return true;
                }}
                return false;
            }};
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const r = el.getBoundingClientRect();
                    if (r.width <= 20 || r.height <= 20) continue;
                    if (isLocalUpload(el)) {{
                        return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                    }}
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn probe_attachment_status(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<AttachmentStatus, DomError> {
    let preview_json =
        serde_json::to_string(&selectors.attachment_preview).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const previewSelectors = {preview_json};
            const scope = document.querySelector('input-area-v2, .input-area-container') || document;
            let matched = [];
            for (const q of previewSelectors) {{
                const nodes = Array.from(scope.querySelectorAll(q)).filter(isVis);
                if (nodes.length > 0) {{
                    matched = nodes;
                    break;
                }}
            }}
            if (matched.length === 0 && scope !== document) {{
                for (const q of previewSelectors) {{
                    const nodes = Array.from(document.querySelectorAll(q)).filter(isVis);
                    if (nodes.length > 0) {{
                        matched = nodes;
                        break;
                    }}
                }}
            }}
            const spinnerSel = 'mat-spinner, mat-progress-spinner, mat-progress-bar, [role="progressbar"], .loading-spinner';
            let loading = Array.from(scope.querySelectorAll(spinnerSel)).some(isVis);
            if (!loading) {{
                for (const node of matched) {{
                    if (Array.from(node.querySelectorAll(spinnerSel)).some(isVis)) {{
                        loading = true;
                        break;
                    }}
                }}
            }}
            let images_ready = true;
            for (const node of matched) {{
                for (const img of node.querySelectorAll('img')) {{
                    if (!isVis(img)) continue;
                    if (!img.complete || img.naturalWidth <= 0) {{
                        images_ready = false;
                        break;
                    }}
                }}
                if (!images_ready) break;
            }}
            let upload_error = '';
            const quota = Array.from(document.querySelectorAll('freemium-file-upload-quota-exceeded-disclaimer')).find(isVis);
            if (quota) {{
                upload_error = (quota.innerText || 'file upload quota exceeded').trim();
            }} else {{
                const errKeywords = ['failed', 'error', 'unsupported', 'too large', "can't upload", 'cannot upload', 'limit', 'exceeded', '失败', '不支持', '过大', '上限'];
                for (const el of document.querySelectorAll('snack-bar-container, [role="alert"]')) {{
                    if (!isVis(el) || el.closest('model-response, message-content, user-query')) continue;
                    const txt = (el.innerText || '').trim();
                    const lower = txt.toLowerCase();
                    if (errKeywords.some(kw => lower.includes(kw))) {{
                        upload_error = txt;
                        break;
                    }}
                }}
            }}
            return {{
                preview_count: matched.length,
                loading,
                images_ready,
                upload_error,
            }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    serde_json::from_value(val)
        .map_err(|e| DomError::AttachmentFailed(format!("invalid attachment status response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sentinel_line_from_reply() {
        let reply = "Summary of changes.\nGEMINIX_DONE: {\"status\":\"completed\",\"summary\":\"Fixed bug\",\"changed_files\":[\"src/lib.rs\"],\"risk_points\":[\"Needs manual smoke check\"]}";
        let parsed = parse_sentinel(reply).unwrap();
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Fixed bug");
        assert_eq!(parsed.changed_files, vec!["src/lib.rs"]);
        assert_eq!(parsed.risk_points, vec!["Needs manual smoke check"]);
    }

    #[test]
    fn parse_sentinel_ignores_fenced_code_blocks() {
        let inside_only = "Example:\n```json\nGEMINIX_DONE: {\"status\":\"completed\",\"summary\":\"Fake\"}\n```\nDone.";
        assert!(parse_sentinel(inside_only).is_none());

        let tilde_only = "Example:\n~~~\nGEMINIX_DONE: {\"status\":\"completed\",\"summary\":\"Fake tilde\"}\n~~~\n";
        assert!(parse_sentinel(tilde_only).is_none());

        let real_after_fence = "```text\nGEMINIX_DONE: {\"status\":\"failed\",\"summary\":\"Fake\"}\n```\nGEMINIX_DONE: {\"status\":\"completed\",\"summary\":\"Real\",\"risk_points\":[\"r1\"]}";
        let parsed = parse_sentinel(real_after_fence).unwrap();
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Real");
        assert_eq!(parsed.risk_points, vec!["r1"]);
    }

    #[test]
    fn nonce_result_requires_an_exact_ordered_pair_and_nonempty_content() {
        let nonce = "9ca1047b3875d62e";
        let (open, close) = result_delimiters(nonce);
        let reply = format!("Start\n{open}\n# Findings\nsrc/lib.rs:12\n{close}\nEnd");
        assert_eq!(
            extract_nonce_result(&reply, nonce),
            Some("# Findings\nsrc/lib.rs:12")
        );
        for invalid in [
            format!("{close} findings {open}"),
            format!("{open} findings"),
            format!("{open} \n {close}"),
            format!("{open} {open} findings {close}"),
            format!("{close} {open} findings {close}"),
            format!("{open} findings {close} {close}"),
            format!("{open} findings {close} {open}"),
            reply.replace("9ca1047b3875d62e", "9ca1047b3875d62f"),
        ] {
            assert_eq!(extract_nonce_result(&invalid, nonce), None, "{invalid}");
        }
    }

    #[test]
    fn matches_ui_mode_and_web_model_tokens_strictly() {
        assert!(ui_mode_matches(Some("task"), "Task"));
        assert!(!ui_mode_matches(Some("chat"), "Task"));
        assert!(!ui_mode_matches(None, "task"));

        assert!(web_model_matches(Some("Helium"), "Helium"));
        assert!(web_model_matches(
            Some("Everyday help Helium New"),
            "helium"
        ));
        assert!(!web_model_matches(
            Some("Everyday help Helium New"),
            "Hydrogen"
        ));
        assert!(web_model_matches(Some("Hydrogen"), "Hydrogen"));
        assert!(web_model_matches(
            Some("Everyday help 4 Hydrogen"),
            "hydrogen"
        ));
        assert!(web_model_matches(Some("4 Hydrogen"), "4 hydrogen"));
        assert!(web_model_matches(Some("深度思考 · Pro"), "深度思考"));
        assert!(!web_model_matches(Some("Neon"), "Hydrogen"));
        assert!(!web_model_matches(Some("Neon Medium"), "Hydrogen"));
        assert!(!web_model_matches(None, "Hydrogen"));
    }

    #[test]
    fn picks_highest_priority_matching_candidate_model() {
        let candidates = vec!["Hydrogen".into(), "Pro".into(), "Thinking".into()];
        let available1 = vec!["Flash".into(), "Pro".into(), "Hydrogen".into()];
        assert_eq!(
            pick_matching_candidate(&candidates, &available1),
            Some("Hydrogen")
        );

        let available2 = vec!["Flash".into(), "Thinking".into(), "Pro".into()];
        assert_eq!(
            pick_matching_candidate(&candidates, &available2),
            Some("Pro")
        );

        let available3 = vec!["Flash".into(), "Neon".into()];
        assert_eq!(pick_matching_candidate(&candidates, &available3), None);
    }

    #[test]
    fn selectors_toml_supports_attachment_fields_and_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.toml");
        fs::write(&legacy, "input = ['div.custom-input']\n").unwrap();
        let parsed_legacy = DomSelectors::load_optional(Some(&legacy)).unwrap();
        assert_eq!(parsed_legacy.input, vec!["div.custom-input"]);
        assert!(!parsed_legacy.upload_button.is_empty());
        assert!(!parsed_legacy.upload_menu_item.is_empty());
        assert!(!parsed_legacy.file_input.is_empty());
        assert!(!parsed_legacy.attachment_preview.is_empty());

        let custom = dir.path().join("custom.toml");
        fs::write(
            &custom,
            r#"
upload_button = ["button.my-upload"]
upload_menu_item = [".my-menu-item"]
file_input = ["input.my-file"]
attachment_preview = [".my-preview"]
"#,
        )
        .unwrap();
        let parsed_custom = DomSelectors::load_optional(Some(&custom)).unwrap();
        assert_eq!(parsed_custom.upload_button, vec!["button.my-upload"]);
        assert_eq!(parsed_custom.upload_menu_item, vec![".my-menu-item"]);
        assert_eq!(parsed_custom.file_input, vec!["input.my-file"]);
        assert_eq!(parsed_custom.attachment_preview, vec![".my-preview"]);
    }

    #[test]
    fn assistant_message_prefers_message_content_and_sentinel_ignores_trailing_chrome() {
        let selectors = DomSelectors::default();
        let mc_idx = selectors
            .assistant_message
            .iter()
            .position(|s| s == "message-content")
            .expect("message-content selector present");
        let mr_idx = selectors
            .assistant_message
            .iter()
            .position(|s| s == "model-response")
            .expect("model-response selector present");
        assert!(mc_idx < mr_idx);

        let reply = "Summary\nGEMINIX_DONE: {\"task_id\":\"t_123\",\"status\":\"completed\",\"summary\":\"Recon ok\"}\n<<>>\nComplete";
        let parsed = parse_sentinel(reply).expect("sentinel parsed despite trailing chrome");
        assert_eq!(parsed.task_id.as_deref(), Some("t_123"));
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Recon ok");
    }

    #[test]
    fn pick_selectable_candidates_skips_disabled_and_falls_back() {
        let candidates = vec!["Carbon".into(), "Neon".into(), "Hydrogen".into()];
        let options = vec![
            ModelOptionState {
                label: "Code & complex work 4 Carbon".into(),
                disabled: true,
            },
            ModelOptionState {
                label: "Neon".into(),
                disabled: false,
            },
            ModelOptionState {
                label: "Hydrogen".into(),
                disabled: false,
            },
        ];
        assert_eq!(
            pick_selectable_candidates(&candidates, &options),
            vec!["Neon", "Hydrogen"]
        );
    }

    #[test]
    fn probe_helpers_never_contain_dot_click_literal() {
        assert!(!PROBE_HELPERS.contains(".click("));
        assert!(!MENTION_HELPERS.contains(".click("));
    }

    #[test]
    fn gemini_tab_urls_match_normalizes_trailing_slash_and_ignores_query() {
        assert!(gemini_tab_urls_match(
            "https://gemini.google.com/app/abc123/",
            "https://gemini.google.com/app/abc123?hl=en"
        ));
        assert!(!gemini_tab_urls_match(
            "https://gemini.google.com/app/abc123",
            "https://gemini.google.com/app/def456"
        ));
        assert!(!gemini_tab_urls_match(
            "https://example.com/app/abc123",
            "https://gemini.google.com/app/abc123"
        ));
    }

    #[test]
    fn dom_selectors_load_mention_chip_defaults_and_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy_mention.toml");
        fs::write(&legacy, "mention_option = ['.custom-mention-item']\n").unwrap();
        let parsed = DomSelectors::load_optional(Some(&legacy)).unwrap();
        assert_eq!(parsed.mention_option, vec![".custom-mention-item"]);
        assert!(
            parsed
                .mention_chip
                .iter()
                .any(|s| s.contains("data-at-mention-chip"))
        );

        let custom = dir.path().join("custom_chip.toml");
        fs::write(&custom, "mention_chip = ['.my-chip']\n").unwrap();
        let parsed_custom = DomSelectors::load_optional(Some(&custom)).unwrap();
        assert_eq!(parsed_custom.mention_chip, vec![".my-chip"]);
    }

    #[test]
    fn page_probe_deserializes_legacy_18_field_json_with_defaults() {
        let legacy_json = serde_json::json!({
            "url": "https://gemini.google.com/app/abc",
            "page_lang": "en",
            "ready_state": "complete",
            "logged_in": true,
            "login_redirect": false,
            "captcha_or_rate_limit": true,
            "rate_limited": false,
            "retry_after_sec": null,
            "input_ready": true,
            "send_enabled": true,
            "generating": false,
            "approval_card_visible": false,
            "reply_count": 2,
            "last_reply_len": 120,
            "last_reply_fingerprint": 42,
            "last_reply_preview": "Done",
            "ui_mode": "task",
            "web_model": "Hydrogen"
        });
        let probe: PageProbe = serde_json::from_value(legacy_json).unwrap();
        assert!(probe.captcha_required);
        assert!(probe.approval_card.is_none());
        assert!(probe.continue_prompt.is_none());
        assert!(!probe.thinking);
        assert!(!probe.tool_running);
        assert_eq!(probe.user_turn_count, None);
        assert_eq!(probe.assistant_turn_count, None);
        assert_eq!(probe.last_turn_id, None);
        assert_eq!(probe.input_text_len, None);
        assert_eq!(probe.dom_phase, DomPhase::Unknown);
        assert_eq!(probe.compute_dom_phase(), DomPhase::Blocked);
    }

    #[test]
    fn dom_selectors_toml_preserves_legacy_defaults_and_supports_v2_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy_v1.toml");
        fs::write(&legacy, "send_button = ['button.custom-send']\n").unwrap();
        let parsed_legacy = DomSelectors::load_optional(Some(&legacy)).unwrap();
        assert_eq!(parsed_legacy.send_button, vec!["button.custom-send"]);
        assert!(!parsed_legacy.user_turn.is_empty());
        assert!(!parsed_legacy.assistant_turn.is_empty());
        assert!(!parsed_legacy.continue_button.is_empty());
        assert!(!parsed_legacy.thinking_indicator.is_empty());
        assert!(!parsed_legacy.tool_running_indicator.is_empty());

        let custom = dir.path().join("v2_custom.toml");
        fs::write(
            &custom,
            r#"
user_turn = ["custom-user"]
assistant_turn = ["custom-assistant"]
continue_button = ["button.custom-continue"]
thinking_indicator = [".custom-thinking"]
tool_running_indicator = [".custom-tool-running"]
"#,
        )
        .unwrap();
        let parsed_custom = DomSelectors::load_optional(Some(&custom)).unwrap();
        assert_eq!(parsed_custom.user_turn, vec!["custom-user"]);
        assert_eq!(parsed_custom.assistant_turn, vec!["custom-assistant"]);
        assert_eq!(
            parsed_custom.continue_button,
            vec!["button.custom-continue"]
        );
        assert_eq!(parsed_custom.thinking_indicator, vec![".custom-thinking"]);
        assert_eq!(
            parsed_custom.tool_running_indicator,
            vec![".custom-tool-running"]
        );
    }

    #[test]
    fn dom_phase_priority_and_approval_card_redaction() {
        let mut card = ApprovalCardInfo {
            title: "Approve token ghp_1234567890abcdef1234567890abcdef1234".into(),
            details: "Using Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxIn0.signature1234567890".into(),
            fingerprint: 99,
            scope: "overlay".into(),
            allow_once: Some(ApprovalButtonInfo {
                label: "Allow once".into(),
                point: None,
            }),
            always_allow: None,
            deny: None,
        };
        sanitize_approval_card(&mut card);
        assert!(!card.title.contains("ghp_1234567890"));
        assert!(!card.details.contains("eyJhbGciOiJIUzI1Ni"));

        let mut probe = PageProbe {
            approval_card: Some(card),
            approval_card_visible: true,
            login_redirect: true,
            tool_running: true,
            thinking: true,
            generating: true,
            continue_prompt: Some(ContinuePromptInfo {
                label: "Continue".into(),
                prompt_text: String::new(),
                fingerprint: 1,
                point: None,
            }),
            input_ready: true,
            ..Default::default()
        };
        assert_eq!(probe.compute_dom_phase(), DomPhase::AwaitingApproval);

        probe.approval_card = None;
        probe.approval_card_visible = false;
        assert_eq!(probe.compute_dom_phase(), DomPhase::Blocked);

        probe.login_redirect = false;
        assert_eq!(probe.compute_dom_phase(), DomPhase::ToolRunning);

        probe.tool_running = false;
        assert_eq!(probe.compute_dom_phase(), DomPhase::Thinking);

        probe.thinking = false;
        assert_eq!(probe.compute_dom_phase(), DomPhase::Streaming);

        probe.generating = false;
        assert_eq!(probe.compute_dom_phase(), DomPhase::ContinuePrompt);

        probe.continue_prompt = None;
        assert_eq!(probe.compute_dom_phase(), DomPhase::Idle);

        probe.input_ready = false;
        assert_eq!(probe.compute_dom_phase(), DomPhase::Unknown);
    }
}
