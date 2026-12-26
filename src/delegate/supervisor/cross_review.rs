use std::path::PathBuf;
use std::sync::Arc;

use crate::gemini_dom::DomSelectors;

use super::super::DelegateOptions;
use super::super::report::DelegateReport;
use super::super::review::{
    CrossReviewSummary, build_cross_review_options, should_skip_cross_review,
    summarize_cross_review_result,
};
use super::launch::{LaunchOutcome, launch_phase1};
use super::phase2::run_phase2_without_review;
use super::{ApprovalPolicy, DelegateStartRequest, DelegateSupervisor};

pub(super) struct CrossReviewInput {
    pub(super) primary_opts: DelegateOptions,
    pub(super) primary_report: DelegateReport,
    pub(super) workspace_root: Option<PathBuf>,
    pub(super) selectors: DomSelectors,
    pub(super) no_notify: bool,
}

pub(super) async fn run_cross_review_in_supervisor(
    sup: Arc<DelegateSupervisor>,
    input: CrossReviewInput,
) -> CrossReviewSummary {
    if let Some(skipped) =
        should_skip_cross_review(&input.primary_report, input.workspace_root.as_deref())
    {
        return skipped;
    }

    let review_opts = build_cross_review_options(&input.primary_opts, &input.primary_report);
    let lease_owner = review_opts.lease_owner.clone();
    let review_req = DelegateStartRequest {
        prompt: review_opts.prompt,
        constraints: review_opts.constraints,
        acceptance_criteria: review_opts.acceptance_criteria,
        acceptance_commands: review_opts.acceptance_commands,
        acceptance_cwd: review_opts.acceptance_cwd,
        acceptance_timeout_sec: review_opts.acceptance_timeout_sec,
        max_acceptance_retries: review_opts.max_acceptance_retries,
        template: review_opts.template,
        context_files: review_opts.context_files,
        attachments: review_opts.attachments,
        attach_any: review_opts.attach_any,
        review_feedback: review_opts.review_feedback,
        cdp_port: review_opts.cdp_port,
        mention: review_opts.mention,
        ui_mode: review_opts.ui_mode,
        task_reasoning: review_opts.task_reasoning,
        web_model_candidates: review_opts.web_model_candidates,
        continue_chat: review_opts.continue_chat,
        force: review_opts.force,
        timeout_sec: review_opts.timeout_sec,
        approval_timeout_sec: review_opts.approval_timeout_sec,
        nudge_once: review_opts.nudge_once,
        allow_text_sentinel: review_opts.allow_text_sentinel,
        selectors: Some(input.selectors),
        workspace: None,
        target_dir: None,
        auto_switch_workspace: false,
        allow_cross_root: false,
        report_path: None,
        max_stdout_bytes: review_opts.max_stdout_bytes,
        cross_review: false,
        review_model_candidates: Vec::new(),
        review_timeout_sec: review_opts.review_timeout_sec,
        fail_on_review_blocker: false,
        persist_session: false,
        batch_id: review_opts.batch_id,
        batch_index: review_opts.batch_index,
        allowed_write_globs: Vec::new(),
        forbidden_paths: Vec::new(),
        managed: None,
        detach: false,
        approval_policy: ApprovalPolicy::FailFast,
        client_cwd: None,
        ready_timeout_sec: None,
        attach_timeout_sec: None,
        connecting_stall_sec: None,
        no_notify: input.no_notify,
    };

    let launch_res = launch_phase1(Arc::clone(&sup), review_req, lease_owner).await;
    let outcome = match launch_res {
        Ok(LaunchOutcome::Immediate(resp)) => match resp.delegate_report {
            Some(rep) => Ok(rep),
            None => Err(super::super::DelegateError::new(
                super::super::DelegateErrorKind::LocalError,
                "cross-review returned without a report",
            )),
        },
        Ok(LaunchOutcome::Spawn { context, .. }) => {
            Ok(run_phase2_without_review(Arc::clone(&sup), context).await)
        }
        Err(err) => Err(err),
    };

    summarize_cross_review_result(outcome)
}
