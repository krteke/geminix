use tokio_util::sync::CancellationToken;

use super::args::{GetPendingTaskArgs, ReportTaskDoneArgs, ScopedExecArgs, ShellExecArgs};
use super::context_files::{
    ContextTarget, DEFAULT_WHOLE_FILE_MAX_LINES, MAX_CONTEXT_BUDGET_BYTES, MAX_CONTEXT_FILES,
    parse_context_anchor, unique_symbol,
};
use super::helpers::{poisoned, problem, tail_utf8};
use super::{AgentTools, TaskBinding, ToolResult, ToolText};
use crate::redact::{PLACEHOLDER_PREFIX, TextKind, text_kind_for_command};
use crate::shell::Shell;
use crate::state::CommandRecord;
use crate::task_bus::{
    AcceptanceAttempt, AcceptanceCommandResult, AcceptanceRecordInput, ReportStatus,
    ReportSubmission, TaskRecord, TaskStatus, TaskTemplate, result_delimiters,
};

impl AgentTools {
    pub fn get_pending_task(&self, args: GetPendingTaskArgs) -> String {
        if !self.enable_delegate {
            return "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true".to_owned();
        }
        self.json_response(self.get_pending_task_inner(args), Some(self.response_bytes))
    }

    pub(super) fn get_pending_task_inner(&self, args: GetPendingTaskArgs) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let Some(task) = bus.claim_pending_task(args.task_id.as_deref())? else {
            return Ok(serde_json::json!({
                "has_task": false,
                "message": "No pending delegated task."
            })
            .to_string());
        };
        let read_only = task.template.is_some_and(TaskTemplate::is_read_only);
        let mut template_instructions = task.template.map(|t| t.instructions().to_owned());
        if let (Some(instructions), Some(nonce)) = (&mut template_instructions, &task.nonce) {
            let (open, close) = result_delimiters(nonce);
            instructions.push_str(&format!(
                "\nWrap the structured result in your final assistant message with the exact delimiters below. Put each delimiter on its own line.\n{open}\n{close}"
            ));
        }
        let mut protocol_parts = vec![if read_only {
            "Use only read-only tools and return the result in your final assistant message."
                .to_owned()
        } else {
            "Explore with read-only tools first, batch edits into minimal safe_patch calls with verify, and call report_task_done when finished.".to_owned()
        }];
        if let Some(instr) = &template_instructions {
            protocol_parts.push(instr.clone());
        }
        let acceptance_gate_notice = if !read_only && !task.acceptance_commands.is_empty() {
            let notice = "ACCEPTANCE GATE: report_task_done(status=\"completed\") runs acceptance_commands once per acceptance_attempt (default 1). After fixing a failure, pass the returned next_acceptance_attempt as acceptance_attempt. Repeating a recorded attempt returns the recorded result without re-running commands. Exhausting max_acceptance_retries marks the task failed.".to_owned();
            protocol_parts.push(notice.clone());
            Some(notice)
        } else {
            None
        };
        let mut payload = serde_json::json!({
            "has_task": true,
            "task_id": task.task_id,
            "mode": task.mode,
            "template": task.template,
            "template_instructions": template_instructions,
            "prompt": task.prompt,
            "constraints": task.constraints,
            "acceptance_criteria": task.acceptance_criteria,
            "acceptance_commands": task.acceptance_commands,
            "acceptance_cwd": task.acceptance_cwd,
            "acceptance_timeout_sec": task.acceptance_timeout_sec,
            "max_acceptance_retries": task.max_acceptance_retries,
            "acceptance_attempts": task.acceptance_attempts,
            "acceptance_gate_notice": acceptance_gate_notice,
            "context_files": task.context_files,
            "allowed_write_globs": task.allowed_write_globs,
            "forbidden_paths": task.forbidden_paths,
            "isolation_branch": task.isolation_branch,
            "review_feedback": task.review_feedback,
            "base_head": task.base_head,
            "protocol_reminder": protocol_parts.join("\n")
        });
        if let Some(nonce) = task.nonce {
            payload["nonce"] = serde_json::Value::String(nonce);
        }
        if let Some(exec_token) = task.exec_token {
            payload["exec_token"] = serde_json::Value::String(exec_token);
        }
        let mut count = task.prompt_redactions;
        for field in [
            "prompt",
            "constraints",
            "acceptance_criteria",
            "acceptance_cwd",
            "context_files",
            "review_feedback",
        ] {
            count += self.redactor.redact_value(&mut payload[field]);
        }
        if let Some(commands) = payload["acceptance_commands"].as_array_mut() {
            for command in commands {
                if let Some(raw) = command.as_str() {
                    let (safe, hits) = self
                        .redactor
                        .redact_counted(text_kind_for_command(raw), raw);
                    *command = safe.into();
                    count += hits;
                }
            }
        }
        let base_response = json_with_count(payload.clone(), count);
        let response_limit = self
            .response_bytes
            .min(base_response.len().saturating_add(MAX_CONTEXT_BUDGET_BYTES));
        let mut inline = Vec::new();
        let mut omitted = Vec::new();

        for (index, raw_entry) in task.context_files.iter().enumerate() {
            let safe_entry = self.redactor.redact(TextKind::Source, raw_entry);
            if index >= MAX_CONTEXT_FILES {
                omitted.push(serde_json::json!({
                    "path": safe_entry,
                    "reason": "item_limit",
                }));
                continue;
            }
            let anchor = match parse_context_anchor(raw_entry) {
                Ok(anchor) => anchor,
                Err(error) => {
                    omitted.push(serde_json::json!({
                        "path": safe_entry,
                        "reason": format!("invalid_anchor: {error}"),
                    }));
                    continue;
                }
            };
            let resolved = match self.resolve_read_path(&anchor.path) {
                Ok(resolved) if resolved.path.is_file() => resolved,
                Ok(_) => {
                    omitted.push(serde_json::json!({
                        "path": safe_entry,
                        "reason": "not_a_regular_file",
                    }));
                    continue;
                }
                Err(_) => {
                    omitted.push(serde_json::json!({
                        "path": safe_entry,
                        "reason": "missing_or_unavailable",
                    }));
                    continue;
                }
            };
            let raw_text =
                match super::helpers::read_text(&resolved.path, self.limits.max_file_bytes()) {
                    Ok(text) => text,
                    Err(_) => {
                        omitted.push(serde_json::json!({
                            "path": safe_entry,
                            "reason": "unreadable",
                        }));
                        continue;
                    }
                };
            let digest = crate::read_output::sha256_hex(raw_text.as_bytes());
            let (safe_text, hits) = self
                .redactor
                .redact_counted(crate::redact::text_kind_for_path(&resolved.path), &raw_text);
            let lines: Vec<&str> = safe_text.lines().collect();
            let total_lines = lines.len();

            let (start, end, anchor_kind, file_truncated) = match &anchor.target {
                ContextTarget::LineRange { start, end } => {
                    if *start > total_lines {
                        omitted.push(serde_json::json!({
                            "path": safe_entry,
                            "reason": "range_out_of_bounds",
                        }));
                        continue;
                    }
                    (*start, (*end).min(total_lines), "range", false)
                }
                ContextTarget::Symbol(symbol_name) => {
                    if !crate::symbols::supported(&resolved.path) {
                        omitted.push(serde_json::json!({
                            "path": safe_entry,
                            "reason": "symbols_unsupported",
                        }));
                        continue;
                    }
                    let symbols = crate::symbols::extract(&resolved.path, &raw_text);
                    let found = match unique_symbol(&symbols, symbol_name) {
                        Ok(found) => found,
                        Err(reason) => {
                            omitted.push(serde_json::json!({
                                "path": safe_entry,
                                "reason": reason,
                            }));
                            continue;
                        }
                    };
                    if found.lines.0 == 0 || found.lines.0 > total_lines {
                        omitted.push(serde_json::json!({
                            "path": safe_entry,
                            "reason": "range_out_of_bounds",
                        }));
                        continue;
                    }
                    (
                        found.lines.0,
                        found.lines.1.min(total_lines).max(found.lines.0),
                        "symbol",
                        false,
                    )
                }
                ContextTarget::WholeFile => (
                    1,
                    total_lines.min(DEFAULT_WHOLE_FILE_MAX_LINES),
                    "file",
                    total_lines > DEFAULT_WHOLE_FILE_MAX_LINES,
                ),
            };

            let safe_path = self
                .redactor
                .redact(TextKind::Source, &resolved.display_path);
            let build_section = |end_line: usize, budget_truncated: bool| {
                let text = if end_line >= start && total_lines > 0 {
                    lines[start - 1..end_line].join("\n")
                } else {
                    String::new()
                };
                let mut section = serde_json::json!({
                    "path": safe_path,
                    "anchor": anchor_kind,
                    "start_line": start,
                    "end_line": end_line,
                    "sha256_prefix": &digest[..16],
                    "text": text,
                });
                if budget_truncated {
                    section["truncated"] = serde_json::json!(true);
                    section["next_start_line"] = serde_json::json!(end_line + 1);
                } else if file_truncated {
                    section["file_truncated"] = serde_json::json!(true);
                    section["next_start_line"] = serde_json::json!(end_line + 1);
                }
                section
            };

            let fits_budget = |candidate_inline: &[serde_json::Value], candidate_hits: usize| {
                let mut trial = payload.clone();
                trial["context"] = serde_json::json!(candidate_inline);
                json_with_count(trial, count + candidate_hits).len() <= response_limit
            };

            let mut chosen = None;
            let mut full_trial = inline.clone();
            full_trial.push(build_section(end, false));
            if fits_budget(&full_trial, hits) {
                chosen = Some((end, false));
            } else if end > start {
                let mut low = start;
                let mut high = end - 1;
                while low <= high {
                    let mid = low + (high - low) / 2;
                    let mut trial_inline = inline.clone();
                    trial_inline.push(build_section(mid, true));
                    if fits_budget(&trial_inline, hits) {
                        chosen = Some((mid, true));
                        low = mid + 1;
                    } else if mid == 0 {
                        break;
                    } else {
                        high = mid - 1;
                    }
                }
            }

            if let Some((chosen_end, budget_truncated)) = chosen {
                inline.push(build_section(chosen_end, budget_truncated));
                count += hits;
            } else {
                omitted.push(serde_json::json!({
                    "path": safe_entry,
                    "reason": "budget",
                }));
            }
        }

        if !inline.is_empty() {
            payload["context"] = inline.into();
        }
        if !omitted.is_empty() {
            let mut with_omitted = payload.clone();
            with_omitted["context_omitted"] = omitted.into();
            if json_with_count(with_omitted.clone(), count).len() <= self.response_bytes {
                payload = with_omitted;
            }
        }
        Ok(json_with_count(payload, count))
    }

    pub async fn report_task_done(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> String {
        self.report_task_done_bound(args, None, cancel).await
    }

    pub(super) async fn report_task_done_bound(
        &self,
        args: ReportTaskDoneArgs,
        exec_token: Option<&str>,
        cancel: CancellationToken,
    ) -> String {
        if !self.enable_delegate {
            return "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true".to_owned();
        }
        self.json_response(
            self.report_task_done_inner(args, exec_token, cancel).await,
            Some(super::MUTATION_RESPONSE_BYTES),
        )
    }

    pub(super) async fn report_task_done_inner(
        &self,
        args: ReportTaskDoneArgs,
        exec_token: Option<&str>,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let task = bus.get_task(&args.task_id)?.task;
        if let Some(token) = exec_token
            && task.exec_token.as_deref() != Some(token)
        {
            return Err(problem("exec_token does not match delegated task"));
        }
        let binding = TaskBinding {
            task_id: Some(args.task_id.clone()),
            exec_token: exec_token.map(str::to_owned),
        };
        let mut redacted = 0;
        let mut sanitized = serde_json::json!({
            "summary": args.summary,
            "changed_files": args.changed_files,
            "verification": args.verification,
            "blockers": args.blockers,
            "questions": args.questions,
            "risk_points": args.risk_points,
        });
        redacted += self.redactor.redact_value(&mut sanitized);
        let args = ReportTaskDoneArgs {
            task_id: args.task_id,
            status: args.status,
            acceptance_attempt: args.acceptance_attempt,
            summary: serde_json::from_value(sanitized["summary"].take())?,
            changed_files: serde_json::from_value(sanitized["changed_files"].take())?,
            verification: serde_json::from_value(sanitized["verification"].take())?,
            blockers: serde_json::from_value(sanitized["blockers"].take())?,
            questions: serde_json::from_value(sanitized["questions"].take())?,
            risk_points: serde_json::from_value(sanitized["risk_points"].take())?,
        };
        if task.template.is_some_and(TaskTemplate::is_read_only) {
            return Err(problem(
                "Use the final response format from get_pending_task for this read-only task.",
            ));
        }
        if args.status == ReportStatus::Completed {
            if !task.acceptance_commands.is_empty() {
                let _operation = tokio::select! {
                    _ = cancel.cancelled() => return Err(problem("execution was cancelled")),
                    operation = self.mutation.lock() => operation,
                };
                let task = bus.get_task(&args.task_id)?.task;
                let attempt = args.acceptance_attempt.unwrap_or(1);
                if let Some(previous) = task
                    .acceptance_history
                    .iter()
                    .find(|entry| entry.attempt == attempt)
                {
                    return Ok(if previous.passed {
                        acceptance_success_json(&task, attempt, redacted)
                    } else {
                        acceptance_failure_json(&task, previous, redacted)
                    });
                }
                if task.status.is_terminal() {
                    return Err(problem(format!(
                        "task {} is already finalized with status {:?}",
                        task.task_id, task.status
                    )));
                }
                self.check_mutation_for_binding(&binding)?;
                ensure_task_not_revoked(bus, &args.task_id, exec_token)?;
                let acceptance_guard = bus.begin_acceptance(&args.task_id, attempt)?;
                let cwd = if let Some(ref dir) = task.acceptance_cwd {
                    Some(crate::shell::resolve_cwd_with_sandbox(
                        &self.sandbox,
                        Some(dir),
                    )?)
                } else {
                    None
                };
                let timeout_ms = task
                    .acceptance_timeout_sec
                    .clamp(1, 600)
                    .saturating_mul(1000);
                let gate_started = std::time::Instant::now();
                let mut results = Vec::with_capacity(task.acceptance_commands.len());
                for cmd in &task.acceptance_commands {
                    if cancel.is_cancelled() {
                        return Err(problem("execution was cancelled"));
                    }
                    self.check_mutation_for_binding(&binding)?;
                    ensure_task_not_revoked(bus, &args.task_id, exec_token)?;
                    let cmd_started = std::time::Instant::now();
                    if cmd.contains(PLACEHOLDER_PREFIX) {
                        return Err(problem(
                            "acceptance command contains a redaction placeholder; submit a new task using environment references",
                        ));
                    }
                    let kind = text_kind_for_command(cmd);
                    let mut res = if let Some(preset_spec) = cmd.strip_prefix("preset:") {
                        let mut parts = preset_spec.split_whitespace();
                        let preset_name = parts.next().unwrap_or("");
                        let preset_args: Vec<String> = parts.map(str::to_owned).collect();
                        if preset_name.is_empty() {
                            AcceptanceCommandResult {
                                command: cmd.clone(),
                                passed: false,
                                exit_code: None,
                                timed_out: false,
                                duration_ms: cmd_started.elapsed().as_millis() as u64,
                                output_tail: "empty preset name".to_owned(),
                            }
                        } else {
                            match self
                                .executor
                                .execute_with_override(
                                    preset_name,
                                    &preset_args,
                                    cwd.as_deref(),
                                    timeout_ms,
                                    cancel.clone(),
                                )
                                .await
                            {
                                Ok(exec_res) => AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: exec_res.passed(),
                                    exit_code: exec_res.exit_code,
                                    timed_out: exec_res.status == crate::exec::ExecStatus::TimedOut,
                                    duration_ms: exec_res.elapsed_ms as u64,
                                    output_tail: {
                                        redacted += exec_res.redacted;
                                        exec_res.output
                                    },
                                },
                                Err(err) => AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: false,
                                    exit_code: None,
                                    timed_out: false,
                                    duration_ms: cmd_started.elapsed().as_millis() as u64,
                                    output_tail: err.to_string(),
                                },
                            }
                        }
                    } else {
                        match crate::shell::execute_configured(
                            &self.sandbox,
                            cmd,
                            task.acceptance_cwd.as_deref(),
                            Shell::default(),
                            Some(timeout_ms),
                            crate::shell::ShellExecLimits {
                                default_timeout_ms: self.limits.shell_timeout_ms,
                                max_timeout_ms: crate::shell::MAX_ACCEPTANCE_TIMEOUT_MS,
                                max_output_bytes: self.limits.shell_max_output_bytes(),
                            },
                            cancel.clone(),
                            self.cargo_target_dir.as_deref(),
                        )
                        .await
                        {
                            Ok(mut proc_res) => {
                                redacted += self.redactor.filter_process(kind, &mut proc_res);
                                let mut combined = String::new();
                                if !proc_res.stdout.is_empty() {
                                    combined.push_str(&proc_res.stdout);
                                }
                                if !proc_res.stderr.is_empty() {
                                    if !combined.is_empty() && !combined.ends_with('\n') {
                                        combined.push('\n');
                                    }
                                    combined.push_str(&proc_res.stderr);
                                }
                                AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: !proc_res.timed_out
                                        && !proc_res.cancelled
                                        && proc_res.exit_code == Some(0),
                                    exit_code: proc_res.exit_code,
                                    timed_out: proc_res.timed_out,
                                    duration_ms: proc_res.duration_ms,
                                    output_tail: combined,
                                }
                            }
                            Err(err) => AcceptanceCommandResult {
                                command: cmd.clone(),
                                passed: false,
                                exit_code: None,
                                timed_out: false,
                                duration_ms: cmd_started.elapsed().as_millis() as u64,
                                output_tail: err.to_string(),
                            },
                        }
                    };
                    let (command, hits) = self.redactor.redact_counted(kind, &res.command);
                    redacted += hits;
                    res.command = command;
                    let (output, hits) = self.redactor.redact_counted(kind, &res.output_tail);
                    redacted += hits;
                    res.output_tail = tail_utf8(&output, 4096);
                    results.push(res);
                }
                if cancel.is_cancelled() {
                    return Err(problem("execution was cancelled"));
                }
                self.check_mutation_for_binding(&binding)?;
                ensure_task_not_revoked(bus, &args.task_id, exec_token)?;
                let total_duration_ms = gate_started.elapsed().as_millis() as u64;
                if results.iter().all(|r| r.passed) {
                    let (symbols, hits) = self
                        .task_symbols(task.base_head.as_deref(), cancel.clone())
                        .await;
                    redacted += hits;
                    let record = bus.record_acceptance_pass_and_complete(
                        &args.task_id,
                        AcceptanceRecordInput {
                            total_duration_ms,
                            results,
                            summary: args.summary,
                            changed_files: args.changed_files,
                            verification: args.verification,
                            blockers: args.blockers,
                            questions: args.questions,
                            risk_points: args.risk_points,
                            symbol_summary: symbols,
                        },
                    )?;
                    acceptance_guard.disarm();
                    return Ok(acceptance_success_json(
                        &record,
                        record.acceptance_attempts,
                        redacted,
                    ));
                }
                let (record, _, _) = bus.record_acceptance_failure(
                    &args.task_id,
                    AcceptanceRecordInput {
                        total_duration_ms,
                        results,
                        summary: args.summary,
                        changed_files: args.changed_files,
                        verification: args.verification,
                        blockers: args.blockers,
                        questions: args.questions,
                        risk_points: args.risk_points,
                        symbol_summary: None,
                    },
                )?;
                acceptance_guard.disarm();
                let recorded_attempt = record
                    .acceptance_history
                    .last()
                    .expect("record_acceptance_failure appends an attempt");
                return Ok(acceptance_failure_json(&record, recorded_attempt, redacted));
            }
            if task.status == TaskStatus::Completed {
                return Ok(serde_json::json!({
                    "recorded": true,
                    "task_id": task.task_id,
                    "status": task.status,
                })
                .to_string());
            }
            if task.status.is_terminal() {
                return Err(problem(format!(
                    "task {} is already finalized with status {:?}",
                    task.task_id, task.status
                )));
            }
        }
        let symbols = if args.status == ReportStatus::Completed {
            let (symbols, hits) = self.task_symbols(task.base_head.as_deref(), cancel).await;
            redacted += hits;
            symbols
        } else {
            None
        };
        let record = bus.report_task_done(
            &args.task_id,
            ReportSubmission {
                status: args.status,
                summary: args.summary,
                changed_files: args.changed_files,
                verification: args.verification,
                blockers: args.blockers,
                questions: args.questions,
                risk_points: args.risk_points,
                acceptance_passed: None,
                symbol_summary: symbols,
            },
        )?;
        Ok(json_with_count(
            serde_json::json!({
                "recorded": true,
                "task_id": record.task_id,
                "status": record.status,
                "isolation_branch": record.isolation_branch,
                "symbol_summary": record.report.as_ref().and_then(|report| report.symbol_summary.as_ref()),
            }),
            redacted,
        ))
    }

    async fn task_symbols(
        &self,
        base: Option<&str>,
        cancel: CancellationToken,
    ) -> (Option<String>, usize) {
        let text = crate::git_diff::summarize_task(&self.sandbox, base, cancel).await;
        let (safe, redacted) = self.redactor.redact_counted(TextKind::Source, &text);
        let safe = crate::guard::truncate_utf8(&safe, 4096, "\n[symbol summary limited]");
        ((!safe.is_empty()).then_some(safe), redacted)
    }

    pub async fn scoped_exec(&self, args: ScopedExecArgs, cancel: CancellationToken) -> String {
        self.bounded_mutation_text(
            self.scoped_exec_inner(args, &TaskBinding::default(), cancel)
                .await,
        )
        .text
    }

    pub(super) async fn scoped_exec_inner(
        &self,
        args: ScopedExecArgs,
        binding: &TaskBinding,
        cancel: CancellationToken,
    ) -> ToolResult<ToolText> {
        let _operation = self.mutation.lock().await;
        self.check_mutation_for_binding(binding)?;
        // Validation failures are rejected calls, not a failed cargo check.
        self.executor
            .validate(&args.preset, args.args.as_deref().unwrap_or(&[]))?;
        let workdir =
            crate::shell::resolve_cwd_with_sandbox(&self.sandbox, args.subpath.as_deref())?;
        let result = self
            .executor
            .execute_in_dir(
                &args.preset,
                args.args.as_deref().unwrap_or(&[]),
                &workdir,
                args.timeout_ms,
                cancel,
            )
            .await;
        let (passed, text, redacted) = match result {
            Ok(result) => (result.passed(), result.render(), result.redacted),
            Err(error) => {
                let (text, hits) = self
                    .redactor
                    .redact_counted(TextKind::Output, &format!("[execution error] {error}"));
                (false, text, hits)
            }
        };
        if args.args.as_deref().unwrap_or(&[]).is_empty()
            && self.executor.validate_verify(&args.preset).is_ok()
        {
            self.ledger.lock().map_err(poisoned)?.record_verification(
                &args.preset,
                passed,
                &text,
            )?;
        }
        Ok(ToolText { text, redacted })
    }

    pub async fn shell_exec(&self, args: ShellExecArgs, cancel: CancellationToken) -> String {
        self.shell_exec_bound(args, &TaskBinding::default(), cancel)
            .await
    }

    pub(super) async fn shell_exec_bound(
        &self,
        args: ShellExecArgs,
        binding: &TaskBinding,
        cancel: CancellationToken,
    ) -> String {
        if !self.allow_shell_exec {
            return "[ERROR] shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true".to_owned();
        }
        self.json_response(self.shell_exec_inner(args, binding, cancel).await, None)
    }

    pub(super) async fn shell_exec_inner(
        &self,
        args: ShellExecArgs,
        binding: &TaskBinding,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let _operation = tokio::select! {
            _ = cancel.cancelled() => return Err(problem("execution was cancelled before starting")),
            operation = self.mutation.lock() => operation,
        };
        self.check_mutation_for_binding(binding)?;
        let shell = args.shell.unwrap_or_default();
        let shell_name = shell.as_str();
        let mut result = crate::shell::execute_configured(
            &self.sandbox,
            &args.command,
            args.subpath.as_deref(),
            shell,
            args.timeout_ms,
            crate::shell::ShellExecLimits {
                default_timeout_ms: self.limits.shell_timeout_ms,
                max_timeout_ms: crate::shell::MAX_TIMEOUT_MS,
                max_output_bytes: self.limits.shell_max_output_bytes(),
            },
            cancel,
            self.cargo_target_dir.as_deref(),
        )
        .await;
        let kind = text_kind_for_command(&args.command);
        let (command, mut hits) = self.redactor.redact_counted(kind, &args.command);
        if let Ok(result) = &mut result {
            hits += self.redactor.filter_process(kind, result);
        }
        let record = CommandRecord {
            command,
            subpath: self
                .redactor
                .redact(TextKind::Source, args.subpath.as_deref().unwrap_or(".")),
            shell: shell_name.into(),
            timestamp: String::new(),
            duration_ms: result.as_ref().map_or(0, |r| r.duration_ms),
            exit_code: result.as_ref().ok().and_then(|r| r.exit_code),
            timed_out: result.as_ref().is_ok_and(|r| r.timed_out),
            cancelled: result.as_ref().is_ok_and(|r| r.cancelled),
            error: result
                .as_ref()
                .err()
                .map(|error| self.redactor.redact(kind, &error.to_string())),
        };
        let ledger_error = self
            .ledger
            .lock()
            .map_err(poisoned)?
            .record_command(record)
            .err();
        let mut value = match result {
            Ok(result) => serde_json::to_value(result)?,
            Err(error) => {
                let (error, count) = self.redactor.redact_counted(kind, &error.to_string());
                hits += count;
                serde_json::json!({"error": error})
            }
        };
        if let Some(error) = ledger_error {
            value["ledger_error"] = serde_json::Value::String(error.to_string());
        }
        Ok(json_with_count(value, hits))
    }

    fn json_response(&self, result: ToolResult<String>, limit: Option<usize>) -> String {
        let mut value = match result {
            Ok(text) if limit.is_none_or(|limit| text.len() <= limit) => return text,
            Ok(text) => {
                let parsed = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
                let count = parsed["redacted_secrets"].as_u64().unwrap_or(0) as usize;
                let error = parsed["error"].as_str().unwrap_or(
                    "task response exceeds the configured budget; shorten the task or increase [limits] max_response_size",
                );
                return json_with_count(
                    serde_json::json!({
                        "error": crate::guard::truncate_utf8(error, limit.unwrap_or(1024) / 4, "…")
                    }),
                    count,
                );
            }
            Err(error) => serde_json::json!({"error": error.to_string()}),
        };
        let count = self.redactor.redact_value(&mut value);
        json_with_count(value, count)
    }
}

fn ensure_task_not_revoked(
    bus: &crate::task_bus::TaskBus,
    task_id: &str,
    exec_token: Option<&str>,
) -> ToolResult<()> {
    let latest = bus.get_task(task_id)?.task;
    if latest.status.is_terminal() {
        return Err(problem(format!(
            "task {task_id} was terminated ({:?}) before acceptance finished",
            latest.status
        )));
    }
    if latest.status.is_suspended() {
        return Err(problem(format!(
            "task {task_id} is suspended ({:?})",
            latest.status
        )));
    }
    if latest.revoked_at.is_some() {
        return Err(problem(format!("task {task_id} was revoked")));
    }
    if let Some(token) = exec_token
        && latest.exec_token.as_deref() != Some(token)
    {
        return Err(problem("exec_token does not match delegated task"));
    }
    Ok(())
}

fn acceptance_success_json(task: &TaskRecord, attempt: u32, redacted: usize) -> String {
    json_with_count(
        serde_json::json!({
            "recorded": true,
            "task_id": task.task_id,
            "status": task.status,
            "acceptance_passed": true,
            "acceptance_attempt": attempt,
            "acceptance_attempts": task.acceptance_attempts,
            "isolation_branch": task.isolation_branch,
            "symbol_summary": task.report.as_ref().and_then(|report| report.symbol_summary.as_ref()),
        }),
        redacted,
    )
}

fn acceptance_failure_json(
    task: &TaskRecord,
    attempt: &AcceptanceAttempt,
    redacted: usize,
) -> String {
    let failure_details = attempt
        .results
        .iter()
        .filter(|r| !r.passed)
        .map(|r| {
            format!(
                "- command: {}\n  exit_code: {:?}, timed_out: {}\n  output_tail:\n{}",
                r.command, r.exit_code, r.timed_out, r.output_tail
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let next = (!task.status.is_terminal()).then_some(task.acceptance_attempts.saturating_add(1));
    let error = match next {
        Some(next_attempt) => format!(
            "ACCEPTANCE GATE FAILED (attempt {}/{}). Task is NOT completed yet (status remains Running). Please fix the failures below and call report_task_done(status=\"completed\", acceptance_attempt={next_attempt}):\n{failure_details}",
            attempt.attempt, task.max_acceptance_retries
        ),
        None => format!(
            "ACCEPTANCE GATE EXHAUSTED ({}/{}):\n{failure_details}",
            attempt.attempt, task.max_acceptance_retries
        ),
    };
    json_with_count(
        serde_json::json!({
            "recorded": false,
            "task_id": task.task_id,
            "status": task.status,
            "acceptance_attempt": attempt.attempt,
            "next_acceptance_attempt": next,
            "error": error,
        }),
        redacted,
    )
}

fn json_with_count(mut value: serde_json::Value, count: usize) -> String {
    if count > 0 {
        value["redacted_secrets"] = count.into();
    }
    value.to_string()
}
