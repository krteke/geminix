#![forbid(unsafe_code)]

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use clap::Parser;
use geminix::browser::{BrowserOutputFormat, BrowserStartOptions, run_browser_start};
use geminix::config::AppConfig;
use geminix::delegate::{
    BatchCliOptions, DelegateError, DelegateErrorKind, DelegateOptions, DelegateSupervisor,
    DoctorFormat, DoctorOptions, OutputFormat, TaskSubmitOptions, parse_web_model_candidates,
    run_delegate_check_only, run_probe_cdp, run_task_cancel, run_task_status, run_wait,
    run_workspace_add, run_workspace_default, run_workspace_get, run_workspace_list,
    run_workspace_remove, run_workspace_set,
};
use geminix::guard::ExecutionGuard;
use geminix::install_rule::{InstallRuleOptions, run_install_rule};
use geminix::logging::{self, LogMode};
use geminix::paths::{AppPathOverrides, AppPaths};
use geminix::tools::{AgentTools, McpServer, ToolOptions};
use geminix::workspace::{WorkspaceRegistry, WorkspaceSpec};
use tokio_util::sync::CancellationToken;

#[path = "main/auth.rs"]
mod auth;
#[path = "main/cli.rs"]
mod cli;
#[path = "main/managed.rs"]
mod managed;
#[path = "main/mcp_control.rs"]
mod mcp_control;
#[path = "main/server.rs"]
mod server;
#[cfg(test)]
#[path = "main/tests.rs"]
mod tests;

use auth::*;
use cli::*;
use server::*;

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const KEY_LENGTH: usize = 43;
const MAX_MCP_BODY_BYTES: usize = 16 * 1024 * 1024;

async fn bind_loopback_listener(host: &str, port: u16) -> io::Result<tokio::net::TcpListener> {
    match host {
        "127.0.0.1" => tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await,
        "::1" | "[::1]" => tokio::net::TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await,
        _ if host.eq_ignore_ascii_case("localhost") => {
            let mut addrs: Vec<SocketAddr> =
                match tokio::net::lookup_host(("localhost", port)).await {
                    Ok(resolved) => resolved.filter(|addr| addr.ip().is_loopback()).collect(),
                    Err(_) => Vec::new(),
                };
            for fallback in [
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
            ] {
                if !addrs.contains(&fallback) {
                    addrs.push(fallback);
                }
            }
            let mut last_err = None;
            for addr in addrs {
                match tokio::net::TcpListener::bind(addr).await {
                    Ok(listener) => return Ok(listener),
                    Err(err) => last_err = Some(err),
                }
            }
            Err(last_err.unwrap_or_else(|| io::Error::other("failed to bind loopback listener")))
        }
        _ => Err(io::Error::other(
            "--host must be 127.0.0.1, ::1, or localhost",
        )),
    }
}

async fn run(cli: Cli) -> AppResult<()> {
    let paths = AppPaths::resolve_with(&AppPathOverrides {
        state_dir: cli.state_dir,
        cache_dir: cli.cache_dir,
        runtime_dir: cli.runtime_dir,
        ..Default::default()
    })?;
    let config_path = match cli.config {
        Some(path) => std::fs::canonicalize(path)?,
        None => {
            let path = paths.config_file();
            AppPaths::ensure_default_config(&path)?;
            std::fs::canonicalize(path)?
        }
    };
    let config = AppConfig::load(&config_path)?;
    let host = config.effective_host(cli.host.as_deref()).to_owned();
    let port = config.effective_port(cli.port);
    if geminix::local_http::validate_loopback_host(&host).is_err() {
        return Err(io::Error::other("--host must be 127.0.0.1, ::1, or localhost").into());
    }
    let unrestricted_fs = cli.unrestricted_fs || config.gateway.allow_unrestricted_fs;
    let raw_roots: Vec<String> = if !cli.roots.is_empty() {
        cli.roots
    } else {
        config.gateway.workspaces.clone()
    };
    let workspace_specs: Vec<WorkspaceSpec> = if raw_roots.is_empty() {
        if unrestricted_fs {
            vec![WorkspaceSpec {
                alias: None,
                path: std::env::current_dir()?,
            }]
        } else {
            return Err(io::Error::other(
                "--root must be a non-empty existing directory (or configure [gateway] workspaces in config.toml)",
            )
            .into());
        }
    } else {
        let mut specs = Vec::with_capacity(raw_roots.len());
        for raw in &raw_roots {
            let spec = WorkspaceSpec::parse(raw).map_err(io::Error::other)?;
            if spec.path.as_os_str().is_empty() || !spec.path.is_dir() {
                return Err(io::Error::other(format!(
                    "--root must be a non-empty existing directory: {}",
                    spec.path.display()
                ))
                .into());
            }
            specs.push(spec);
        }
        specs
    };
    let key_file = std::path::absolute(match cli.key_file {
        Some(path) => path,
        None => paths.key_file(),
    })?;
    if !unrestricted_fs {
        for spec in &workspace_specs {
            AppConfig::ensure_outside_root(&spec.path, &config_path)?;
            if key_file.exists() {
                AppConfig::ensure_outside_root(&spec.path, &key_file).map_err(|error| {
                    io::Error::other(format!(
                        "secret.key cannot reside inside --root in sandbox mode: {error}"
                    ))
                })?;
            }
        }
    }
    let root = workspace_specs[0].path.clone();
    let cli_read_roots = cli
        .read_roots
        .iter()
        .map(|raw| parse_read_root_arg(raw))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    let mut protected_paths = vec![config_path.clone(), key_file.clone()];
    protected_paths.extend(paths.protected_dirs());
    // Safe-by-default: shell_exec, delegate, read_image, and unrestricted_fs are on only when config.toml or CLI opts in.
    let tools = AgentTools::new_with_config(
        &root,
        &config,
        cli.unrestricted_fs,
        protected_paths.clone(),
        cli_read_roots.clone(),
        cli.allow_broad_read_root,
        &paths,
    )?;
    let unrestricted_fs = tools.is_unrestricted();
    let allow_shell_exec = tools.allow_shell_exec() || cli.enable_shell_exec;
    let enable_delegate = tools.enable_delegate() || cli.enable_delegate;
    let allow_read_image = tools.allow_read_image() || cli.enable_read_image;
    let tools = tools
        .with_shell_exec(allow_shell_exec)
        .with_read_image(allow_read_image)
        .with_delegate(enable_delegate)?;
    let tool_options = ToolOptions {
        allow_shell_exec,
        enable_delegate,
        allow_read_image,
    };
    let listener = bind_loopback_listener(&host, port).await?;
    let address = listener.local_addr()?;
    let log_file = logging::init(
        LogMode::Gateway,
        Some(&paths.gateway_log_file(address.port())),
    );
    let key = load_key(&key_file, cli.rotate_key)?;
    let tools = tools.with_redaction(cli.no_redact, Some(key.as_str()))?;
    let runtime = if enable_delegate {
        Some(Arc::new(geminix::runtime_state::RuntimeState::open(
            &paths.port_state_dir(address.port()),
            &paths.runtime_hooks_dir(address.port()),
        )?))
    } else {
        None
    };
    let tools = if let Some(runtime) = &runtime {
        tools.with_global_task_store(runtime.tasks_path())?
    } else {
        tools
    };
    let shared_bus = tools.task_bus();
    let registry = WorkspaceRegistry::new(workspace_specs[0].alias.as_deref(), tools)
        .map_err(io::Error::other)?;
    for spec in &workspace_specs[1..] {
        let extra = AgentTools::new_with_config(
            &spec.path,
            &config,
            unrestricted_fs,
            protected_paths.clone(),
            cli_read_roots.clone(),
            cli.allow_broad_read_root,
            &paths,
        )?
        .with_shell_exec(allow_shell_exec)
        .with_read_image(allow_read_image)
        .with_redaction(cli.no_redact, Some(key.as_str()))?;
        let extra = if let Some(bus) = &shared_bus {
            extra.with_task_bus(Arc::clone(bus))
        } else {
            extra.with_delegate(false)?
        };
        registry
            .add(spec.alias.as_deref(), extra)
            .map_err(io::Error::other)?;
    }
    let shutdown = CancellationToken::new();
    let guard = ExecutionGuard::new();
    let delegate_config = config.delegate.clone();
    let manager = Arc::new(WorkspaceManager {
        registry: registry.clone(),
        switch_lock: tokio::sync::Mutex::new(()),
        config_path,
        config,
        key_file_path: key_file,
        allow_shell_exec,
        enable_delegate,
        allow_read_image,
        unrestricted_fs,
        protected_paths,
        cli_read_roots,
        allow_broad_read_root: cli.allow_broad_read_root,
        no_redact: cli.no_redact,
        redaction_key: Some(key.as_str().to_owned()),
        runtime,
        paths,
    });
    let server = McpServer::from_registry(registry.clone(), guard.clone(), tool_options);
    let supervisor = enable_delegate.then(|| {
        Arc::new(DelegateSupervisor::new_with_config(
            Arc::new(managed::ManagedHost {
                manager: Arc::clone(&manager),
                server: server.clone(),
            }),
            delegate_config,
        ))
    });
    if let Some(sup) = &supervisor {
        sup.reconcile_startup().await?;
    }
    manager.resume_managed_workspace().await?;
    manager.monitor_managed_tasks(guard.clone(), shutdown.clone(), supervisor.clone());
    let router = app_with_supervisor(
        server,
        manager,
        supervisor,
        key,
        address.port(),
        shutdown.clone(),
    );
    if unrestricted_fs {
        tracing::warn!(
            "geminix --unrestricted-fs is ENABLED (absolute/cross-directory filesystem access; config.toml and secret.key remain protected)"
        );
    }
    tracing::info!(
        %address,
        tools = tool_options.definitions().len(),
        workspaces = registry.len(),
        shell_exec = allow_shell_exec,
        delegate = enable_delegate,
        fs_mode = if unrestricted_fs { "unrestricted" } else { "sandbox" },
        log_file = %log_file.as_deref().map_or_else(|| "stderr-only".to_owned(), |p| p.display().to_string()),
        "geminix gateway listening (stateless Streamable HTTP; private path redacted)"
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("received ctrl-c; cancelling active calls and shutting down gateway");
        guard.cancel_all();
        shutdown.cancel();
    })
    .await?;
    Ok(())
}

fn load_subcommand_config(explicit: Option<&std::path::Path>) -> AppConfig {
    let paths = match AppPaths::resolve() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("geminix: failed to resolve paths: {error}");
            std::process::exit(1);
        }
    };
    match AppConfig::load_optional(explicit, &paths) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("geminix: {error}");
            std::process::exit(1);
        }
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match &cli.command {
        Some(Commands::McpControl { .. }) => {
            logging::init(LogMode::McpControl, None);
        }
        Some(_) => {
            logging::init(LogMode::Cli, None);
        }
        None => {}
    }
    let config_override = cli.config.clone();
    match cli.command {
        Some(Commands::Wait {
            task_id,
            port,
            timeout,
            format,
        }) => {
            let config = load_subcommand_config(config_override.as_deref());
            let port = config.effective_port(port);
            let format = match format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            std::process::exit(run_wait(port, &task_id, timeout, format).await);
        }
        Some(Commands::Delegate(args)) => {
            let args = *args;
            let config = load_subcommand_config(config_override.as_deref());
            let port = config.effective_port(args.port);
            let cdp_port = config.effective_delegate_cdp_port(args.cdp_port);
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            if args.check_only {
                let code = run_delegate_check_only(
                    port,
                    args.target_dir,
                    args.auto_switch_workspace,
                    args.allow_cross_root,
                    format,
                )
                .await;
                std::process::exit(code);
            }
            let prompt = match resolve_prompt(args.task_file, args.prompt) {
                Ok(p) => p,
                Err(error) => {
                    let err = DelegateError::new(DelegateErrorKind::LocalError, error.to_string());
                    eprintln!("geminix delegate: {}", err.message);
                    if format == OutputFormat::Json {
                        println!("{}", err.to_error_json());
                    }
                    std::process::exit(1);
                }
            };
            let continue_chat =
                args.continue_chat || matches!(args.mode, Some(CliChatMode::Continue));
            let mention = config.effective_mention(args.mention);
            let ui_mode = config.effective_ui_mode(args.ui_mode);
            let web_model_candidates =
                parse_web_model_candidates(&config.effective_web_models(&args.web_models));
            let review_model_candidates = parse_web_model_candidates(&args.review_models);
            if args.isolate {
                tracing::info!(
                    base_ref = args.base_ref.as_deref().unwrap_or("HEAD"),
                    "isolate checkout excludes uncommitted workspace changes"
                );
            }
            let managed =
                (args.isolate || args.detach).then(|| geminix::runtime_state::ManagedTaskRequest {
                    isolate: args.isolate,
                    base_ref: args.base_ref,
                    export_patch_only: args.export_patch_only,
                    share_cargo_target: args.share_cargo_target,
                    timeout_sec: args
                        .timeout_sec
                        .saturating_add(if args.cross_review {
                            args.review_timeout_sec
                        } else {
                            0
                        })
                        .saturating_add(60),
                    worker_pid: (!args.detach).then(std::process::id),
                });
            let code = DelegateOptions {
                prompt,
                constraints: args.constraints,
                acceptance_criteria: args.acceptance_criteria,
                acceptance_commands: args.acceptance_commands,
                acceptance_cwd: args.acceptance_cwd,
                acceptance_timeout_sec: args.acceptance_timeout_sec,
                max_acceptance_retries: args.max_acceptance_retries,
                template: args.template,
                context_files: args.context_files,
                attachments: args.attachments,
                attach_any: args.attach_any,
                review_feedback: args.review_feedback,
                port,
                cdp_port,
                mention,
                ui_mode,
                task_reasoning: args.task_reasoning,
                web_model_candidates,
                continue_chat,
                force: args.force,
                timeout_sec: args.timeout_sec,
                approval_timeout_sec: args.approval_timeout_sec,
                nudge_once: !args.no_nudge,
                allow_text_sentinel: args.allow_text_sentinel,
                format,
                selectors_path: args.selectors,
                workspace: args.workspace,
                target_dir: args.target_dir,
                auto_switch_workspace: args.auto_switch_workspace,
                allow_cross_root: args.allow_cross_root,
                report_path: args.report_path,
                max_stdout_bytes: args.max_stdout_bytes,
                cross_review: args.cross_review,
                review_model_candidates,
                review_timeout_sec: args.review_timeout_sec,
                fail_on_review_blocker: args.fail_on_review_blocker,
                persist_session: true,
                batch_id: None,
                batch_index: None,
                managed,
                detach: args.detach,
                allowed_write_globs: args.allowed_write_globs,
                forbidden_paths: args.forbidden_paths,
                lease_owner: None,
            }
            .run()
            .await;
            std::process::exit(code);
        }
        Some(Commands::DelegateBatch(args)) => {
            let config = load_subcommand_config(config_override.as_deref());
            let port = config.effective_port(args.port);
            let cdp_port = config.effective_delegate_cdp_port(args.cdp_port);
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            if args.check_only {
                let code = run_delegate_check_only(
                    port,
                    args.target_dir,
                    args.auto_switch_workspace,
                    args.allow_cross_root,
                    format,
                )
                .await;
                std::process::exit(code);
            }
            let Some(batch_file) = args.batch_file else {
                let err = DelegateError::new(
                    DelegateErrorKind::LocalError,
                    "--batch-file is required unless --check-only is set",
                );
                eprintln!("geminix delegate-batch: {}", err.message);
                if format == OutputFormat::Json {
                    println!("{}", err.to_error_json());
                }
                std::process::exit(1);
            };
            let mention = config.effective_mention(args.mention);
            let ui_mode = config.effective_ui_mode(args.ui_mode);
            let web_model_candidates =
                parse_web_model_candidates(&config.effective_web_models(&args.web_models));
            let code = BatchCliOptions {
                batch_file,
                port,
                cdp_port,
                mention,
                ui_mode,
                task_reasoning: args.task_reasoning,
                web_model_candidates,
                stop_on_error: args.stop_on_error,
                max_stdout_bytes: args.max_stdout_bytes,
                report_path: args.report_path,
                format,
                selectors_path: args.selectors,
                target_dir: args.target_dir,
                auto_switch_workspace: args.auto_switch_workspace,
                allow_cross_root: args.allow_cross_root,
            }
            .run()
            .await;
            std::process::exit(code);
        }
        Some(Commands::Workspace { action }) => {
            let config = load_subcommand_config(config_override.as_deref());
            let code = match action {
                WorkspaceAction::Get { port } => {
                    run_workspace_get(config.effective_port(port)).await
                }
                WorkspaceAction::List { port } => {
                    run_workspace_list(config.effective_port(port)).await
                }
                WorkspaceAction::Set { path, port } => {
                    run_workspace_set(config.effective_port(port), &path).await
                }
                WorkspaceAction::Add {
                    path,
                    name,
                    set_default,
                    port,
                } => {
                    run_workspace_add(
                        config.effective_port(port),
                        &path,
                        name.as_deref(),
                        set_default,
                    )
                    .await
                }
                WorkspaceAction::Remove { name, port } => {
                    run_workspace_remove(config.effective_port(port), &name).await
                }
                WorkspaceAction::Default { name, port } => {
                    run_workspace_default(config.effective_port(port), &name).await
                }
            };
            std::process::exit(code);
        }
        Some(Commands::Doctor(args)) => {
            let config = load_subcommand_config(config_override.as_deref());
            let format = match args.format {
                DoctorCliFormat::Text => DoctorFormat::Text,
                DoctorCliFormat::Json => DoctorFormat::Json,
            };
            let code = DoctorOptions {
                port: config.effective_port(args.port),
                cdp_port: config.effective_delegate_cdp_port(args.cdp_port),
                selectors_path: args.selectors,
                format,
                skip_cdp: args.skip_cdp,
            }
            .run()
            .await;
            std::process::exit(code);
        }
        Some(Commands::Browser { action }) => {
            let config = load_subcommand_config(config_override.as_deref());
            let code = match action {
                BrowserAction::Start(args) => {
                    let format = match args.format {
                        BrowserCliFormat::Text => BrowserOutputFormat::Text,
                        BrowserCliFormat::Json => BrowserOutputFormat::Json,
                    };
                    run_browser_start(
                        BrowserStartOptions::new()
                            .with_cdp_port(config.effective_browser_cdp_port(args.cdp_port))
                            .with_profile_dir(
                                config.effective_browser_profile_dir(args.profile_dir),
                            )
                            .with_browser(config.effective_browser_binary(args.browser))
                            .with_url(config.effective_browser_url(args.url))
                            .with_wait_timeout_sec(
                                config.effective_browser_wait_timeout_sec(args.wait_timeout_sec),
                            )
                            .with_format(format),
                    )
                    .await
                }
            };
            std::process::exit(code);
        }
        Some(Commands::InstallRule(args)) => {
            let code = run_install_rule(InstallRuleOptions {
                agent: args.agent,
                mention: args.mention,
                lang: args.lang,
                scope: args.scope,
                project_dir: args.project_dir,
                ui_mode: args.ui_mode,
                web_model: args.web_model,
                output: args.output,
                dry_run: args.dry_run,
                force: args.force,
            });
            std::process::exit(code);
        }
        Some(Commands::McpControl { port }) => {
            let config = load_subcommand_config(config_override.as_deref());
            let port = config.effective_port(port);
            let code = mcp_control::run_mcp_control(port, config).await;
            std::process::exit(code);
        }
        Some(Commands::Task { action }) => {
            let config = load_subcommand_config(config_override.as_deref());
            let code = match action {
                TaskAction::ProbeCdp {
                    cdp_port,
                    selectors,
                } => {
                    run_probe_cdp(
                        config.effective_delegate_cdp_port(cdp_port),
                        selectors.as_deref(),
                    )
                    .await
                }
                TaskAction::Status { port, task_id } => {
                    run_task_status(config.effective_port(port), task_id.as_deref()).await
                }
                TaskAction::Cancel {
                    port,
                    task_id,
                    abort_inflight,
                } => run_task_cancel(config.effective_port(port), &task_id, abort_inflight).await,
                TaskAction::Submit {
                    port,
                    task_file,
                    prompt,
                    constraints,
                    acceptance_commands,
                    acceptance_criteria,
                    acceptance_cwd,
                    acceptance_timeout_sec,
                    max_acceptance_retries,
                    template,
                    context_files,
                    review_feedback,
                    force,
                } => match resolve_prompt(task_file, prompt) {
                    Ok(p) => {
                        TaskSubmitOptions {
                            prompt: p,
                            constraints,
                            acceptance_criteria,
                            acceptance_commands,
                            acceptance_cwd,
                            acceptance_timeout_sec,
                            max_acceptance_retries,
                            template,
                            context_files,
                            review_feedback,
                            force,
                        }
                        .submit(config.effective_port(port))
                        .await
                    }
                    Err(error) => {
                        eprintln!("geminix task submit: {error}");
                        1
                    }
                },
            };
            std::process::exit(code);
        }
        None => {
            if let Err(error) = run(cli).await {
                eprintln!("geminix: {error}");
                std::process::exit(1);
            }
        }
    }
}
