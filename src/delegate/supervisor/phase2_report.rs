use crate::gemini_dom::SentinelDone;
use crate::redact::TextKind;
use crate::task_bus::{FinalizeTaskRequest, TaskStatus};

use super::super::notify::spawn_info_approval_notification;
use super::super::report::{
    DelegateReport, ReportAssemblyInput, ReportContext, compute_git_diff_stat,
};
use super::super::session::TaskEnvelope;
use super::super::watchdog::{HumanBlock, build_nonce_report, matching_sentinel_for};
use super::super::{DelegateError, DelegateErrorKind};
use super::phase2::Phase2Runner;

pub(super) struct LocalFinalize<'a> {
    pub(super) status: TaskStatus,
    pub(super) summary: &'a str,
    pub(super) blockers: Vec<String>,
    pub(super) abort_inflight: bool,
    pub(super) approval_card: bool,
}

impl Phase2Runner {
    pub(super) fn report_context<'a>(
        &'a self,
        envelope: Option<&'a TaskEnvelope>,
    ) -> ReportContext<'a> {
        let report_override = if self.ctx.is_cross_review_child {
            self.ctx.runtime_report_path.as_deref()
        } else if self.ctx.managed {
            self.ctx
                .runtime_report_path
                .as_deref()
                .or(self.ctx.user_report_path.as_deref())
        } else {
            self.ctx.user_report_path.as_deref()
        };
        ReportContext {
            task_id: &self.ctx.task_id,
            started: self.ctx.started,
            chat_url: Some(self.ctx.current_url.clone()),
            web_meta: &self.ctx.web_meta,
            requested_models: &self.ctx.opts.web_model_candidates,
            envelope,
            workspace_root: self.ctx.workspace_root.as_deref(),
            report_path_override: report_override,
            paths: self.ctx.paths.as_ref(),
            redactor: &self.ctx.redactor,
        }
    }

    pub(super) fn finalize_local_bus(&self, req: LocalFinalize<'_>) {
        let _ = self.bus.finalize_task(
            &self.ctx.task_id,
            FinalizeTaskRequest {
                status: req.status,
                summary: Some(req.summary.to_owned()),
                changed_files: Vec::new(),
                verification: None,
                blockers: req.blockers,
                questions: Vec::new(),
                risk_points: Vec::new(),
                abort_inflight: false,
                approval_card: req.approval_card,
            },
        );
        if req.abort_inflight {
            self.sup.host.execution_guard().cancel_all();
        }
    }

    pub(super) fn finish_human(
        &self,
        envelope: Option<&TaskEnvelope>,
        block: HumanBlock,
        reply: String,
    ) -> DelegateReport {
        if let HumanBlock::RateLimited(retry) = block {
            let model = self
                .ctx
                .web_meta
                .web_model
                .as_deref()
                .or_else(|| {
                    self.ctx
                        .opts
                        .web_model_candidates
                        .first()
                        .map(String::as_str)
                })
                .unwrap_or("*");
            let redacted_model = self.ctx.redactor.redact(TextKind::Source, model);
            let _ = self.sup.host.record_model_cooldown(redacted_model, retry);
            let reason = block.reason();
            self.finalize_local_bus(LocalFinalize {
                status: TaskStatus::RateLimited,
                summary: reason,
                blockers: Vec::new(),
                abort_inflight: false,
                approval_card: false,
            });
            let mut rep = self.report_context(envelope).build_final_report(
                TaskStatus::RateLimited,
                Some(reply),
                Some(reason.into()),
            );
            rep.retry_after_sec = Some(retry);
            rep.update_persisted_full();
            return rep;
        }

        let approval_card = matches!(block, HumanBlock::ApprovalCard);
        if approval_card {
            let card = self.sup.approval_card(&self.ctx.task_id);
            spawn_info_approval_notification(card, self.ctx.redactor.clone(), self.ctx.no_notify);
        }
        let reason = block.reason();
        self.finalize_local_bus(LocalFinalize {
            status: TaskStatus::NeedsHuman,
            summary: reason,
            blockers: vec![reason.to_owned()],
            abort_inflight: false,
            approval_card,
        });
        self.report_context(envelope)
            .build_human_report(reason, reply)
    }

    pub(super) fn finish_nonce_report(
        &self,
        envelope: Option<&TaskEnvelope>,
        status: TaskStatus,
        summary: &str,
        partial_reply: Option<String>,
    ) -> DelegateReport {
        let report = build_nonce_report(
            &self.report_context(envelope),
            status,
            summary,
            partial_reply,
        )
        .report;
        let _ = self.bus.finalize_task(
            &self.ctx.task_id,
            FinalizeTaskRequest {
                status: report.status,
                summary: Some(report.summary.clone()),
                changed_files: Vec::new(),
                verification: None,
                blockers: report.blockers.clone(),
                questions: Vec::new(),
                risk_points: report.risk_points.clone(),
                abort_inflight: false,
                approval_card: false,
            },
        );
        report
    }

    pub(super) fn finish_with_sentinel(
        &self,
        envelope: Option<&TaskEnvelope>,
        sentinel: SentinelDone,
        reply: Option<String>,
        git_stat: Option<String>,
    ) -> DelegateReport {
        let has_acceptance = !self.ctx.opts.acceptance_commands.is_empty()
            || envelope.is_some_and(|e| !e.task.acceptance_commands.is_empty());
        let mut risk_points = sentinel.risk_points;
        let mut blockers = sentinel.blockers;
        let status =
            if has_acceptance && sentinel.status == crate::task_bus::ReportStatus::Completed {
                let reason =
                    "skipped report_task_done; server-side acceptance gate did not run".to_owned();
                if !risk_points.iter().any(|r| r == &reason) {
                    risk_points.push(reason.clone());
                }
                if !blockers.iter().any(|b| b == &reason) {
                    blockers.push(reason);
                }
                TaskStatus::CompletedUnreported
            } else {
                sentinel.status.into()
            };
        let git_stat = git_stat.unwrap_or_else(|| {
            self.ctx
                .workspace_root
                .as_deref()
                .map(compute_git_diff_stat)
                .unwrap_or_default()
        });
        let _ = self.bus.finalize_task(
            &self.ctx.task_id,
            FinalizeTaskRequest {
                status,
                summary: Some(sentinel.summary.clone()),
                changed_files: sentinel.changed_files.clone(),
                verification: sentinel.verification.clone(),
                blockers: blockers.clone(),
                questions: sentinel.questions.clone(),
                risk_points: Vec::new(),
                abort_inflight: false,
                approval_card: false,
            },
        );
        self.report_context(envelope)
            .assemble_and_persist(
                status,
                ReportAssemblyInput {
                    summary: sentinel.summary,
                    changed_files: sentinel.changed_files,
                    verification: sentinel.verification,
                    git_stat,
                    risk_points,
                    questions: sentinel.questions,
                    blockers,
                    web_reply_excerpt: reply,
                    action_required: None,
                    allow_compact_excerpt: false,
                },
            )
            .report
    }

    pub(super) fn finish_with_fallback(
        &self,
        envelope: Option<&TaskEnvelope>,
        reply: Option<String>,
        reply_preview: String,
        reason_override: Option<String>,
    ) -> DelegateReport {
        let git_stat = self
            .ctx
            .workspace_root
            .as_deref()
            .map(compute_git_diff_stat)
            .unwrap_or_default();
        if let Some(reason) = reason_override {
            let blockers = vec![reason.clone()];
            self.finalize_local_bus(LocalFinalize {
                status: TaskStatus::CompletedUnreported,
                summary: &reason,
                blockers: blockers.clone(),
                abort_inflight: false,
                approval_card: false,
            });
            return self
                .report_context(envelope)
                .assemble_and_persist(
                    TaskStatus::CompletedUnreported,
                    ReportAssemblyInput {
                        summary: reason.clone(),
                        git_stat,
                        blockers,
                        web_reply_excerpt: Some(reply.unwrap_or(reply_preview)),
                        action_required: Some(reason),
                        allow_compact_excerpt: true,
                        ..Default::default()
                    },
                )
                .report;
        }
        if let Some(sentinel) = matching_sentinel_for(
            &self.ctx.task_id,
            self.ctx.opts.allow_text_sentinel,
            reply.as_deref(),
        ) {
            return self.finish_with_sentinel(envelope, sentinel, reply, Some(git_stat));
        }
        let looks_like_question = git_stat.trim().is_empty()
            && reply
                .as_deref()
                .is_some_and(|text| text.trim_end().ends_with(['?', '？']));
        let status = if looks_like_question {
            TaskStatus::NeedsInput
        } else {
            TaskStatus::CompletedUnreported
        };
        let fallback_summary = if looks_like_question {
            "Gemini Web asked a clarifying question; see web_reply_excerpt."
        } else {
            "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat."
        };
        self.finalize_local_bus(LocalFinalize {
            status,
            summary: fallback_summary,
            blockers: Vec::new(),
            abort_inflight: false,
            approval_card: false,
        });
        self.report_context(envelope).build_final_report(
            status,
            Some(reply.unwrap_or(reply_preview)),
            None,
        )
    }

    pub(super) fn build_error_report(
        &self,
        envelope: Option<&TaskEnvelope>,
        err: DelegateError,
    ) -> DelegateReport {
        let status = if err.kind == DelegateErrorKind::RateLimited {
            TaskStatus::RateLimited
        } else {
            TaskStatus::Failed
        };
        let mut rep = self
            .report_context(envelope)
            .assemble_and_persist(
                status,
                ReportAssemblyInput {
                    summary: err.message.clone(),
                    blockers: vec![err.message],
                    git_stat: self
                        .ctx
                        .workspace_root
                        .as_deref()
                        .map(compute_git_diff_stat)
                        .unwrap_or_default(),
                    allow_compact_excerpt: true,
                    ..Default::default()
                },
            )
            .report;
        rep.exit_code = err.kind.exit_code();
        rep.exit_reason = err.kind.reason().to_owned();
        rep
    }
}
