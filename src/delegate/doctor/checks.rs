use std::path::Path;

use serde::Serialize;

use crate::browser::{ProfileLockStatus, inspect_profile_lock};
use crate::gemini_dom::PageProbe;

use super::{
    CdpProbeResult, DoctorCheck, DoctorCheckStatus, DoctorOptions, DoctorReport, HealthResponse,
    default_cloudflared_config_dir,
};
use DoctorCheckStatus::{Fail, Pass, Skip, Warn};

const CDP_CHECKS: [&str; 4] = [
    "gemini_tab",
    "gemini_language",
    "gemini_login",
    "gemini_input",
];

#[derive(Clone, Debug, Serialize)]
pub(super) struct TunnelProbe {
    pub active: bool,
    pub provider: Option<String>,
    pub public_origin: Option<String>,
    pub source: Option<String>,
}

pub(super) fn build_doctor_report(
    opts: &DoctorOptions,
    health_res: Result<HealthResponse, String>,
    tunnel_res: Option<TunnelProbe>,
    cdp_res: Option<Result<CdpProbeResult, String>>,
) -> DoctorReport {
    let cloudflared_dir = default_cloudflared_config_dir();
    let profile_dir = crate::paths::AppPaths::resolve()
        .ok()
        .map(|paths| paths.chrome_profile_dir());
    let profile_lock = if !opts.skip_cdp && !cdp_is_connected(cdp_res.as_ref()) {
        profile_dir.as_deref().map(inspect_profile_lock)
    } else {
        None
    };
    build_doctor_report_with_context(
        opts,
        health_res,
        tunnel_res,
        cdp_res,
        cloudflared_dir.as_deref(),
        profile_dir.as_deref(),
        profile_lock.as_ref(),
    )
}

#[cfg(test)]
fn build_doctor_report_with_cloudflared_dir(
    opts: &DoctorOptions,
    health_res: Result<HealthResponse, String>,
    tunnel_res: Option<TunnelProbe>,
    cdp_res: Option<Result<CdpProbeResult, String>>,
    cloudflared_dir: Option<&Path>,
) -> DoctorReport {
    build_doctor_report_with_context(
        opts,
        health_res,
        tunnel_res,
        cdp_res,
        cloudflared_dir,
        None,
        None,
    )
}

fn build_doctor_report_with_context(
    opts: &DoctorOptions,
    health_res: Result<HealthResponse, String>,
    tunnel_res: Option<TunnelProbe>,
    cdp_res: Option<Result<CdpProbeResult, String>>,
    cloudflared_dir: Option<&Path>,
    profile_dir: Option<&Path>,
    profile_lock: Option<&ProfileLockStatus>,
) -> DoctorReport {
    let gateway = gateway_check(opts.port, &health_res);
    let delegate = delegate_mode_check(
        opts.skip_cdp,
        gateway.status == Pass,
        health_res.as_ref().ok(),
    );
    let mut checks = vec![
        gateway,
        tunnel_check(opts.port, tunnel_res.as_ref(), cloudflared_dir),
        delegate,
    ];
    append_cdp_checks(
        &mut checks,
        opts,
        cdp_res.as_ref(),
        profile_dir,
        profile_lock,
    );
    let ok = !checks.iter().any(|c| c.status == Fail);
    let next_steps = checks
        .iter()
        .filter(|c| matches!(c.status, Fail | Warn))
        .filter_map(|c| c.hint.clone())
        .collect();

    DoctorReport {
        ok,
        port: opts.port,
        cdp_port: opts.cdp_port,
        skip_cdp: opts.skip_cdp,
        gateway: health_res.ok(),
        tunnel: tunnel_res,
        cdp: cdp_res.and_then(Result::ok),
        checks,
        next_steps,
    }
}

fn cdp_is_connected(cdp: Option<&Result<CdpProbeResult, String>>) -> bool {
    matches!(
        cdp,
        Some(Ok(cdp)) if cdp.error.is_none() || cdp.page_tabs > 0 || cdp.gemini_tab_found
    )
}

fn check(
    name: &str,
    status: DoctorCheckStatus,
    detail: impl Into<String>,
    hint: Option<String>,
) -> DoctorCheck {
    DoctorCheck {
        name: name.into(),
        status,
        detail: detail.into(),
        hint,
    }
}

fn gateway_check(port: u16, health: &Result<HealthResponse, String>) -> DoctorCheck {
    match health {
        Ok(h) if h.status == "ok" => {
            let ver = h.version.as_deref().unwrap_or("unknown");
            let root = h.root.as_deref().unwrap_or("unknown");
            let fs_mode = h.fs_mode.as_deref().unwrap_or("unknown");
            let tools = h
                .tools
                .map_or_else(|| "unknown".to_owned(), |t| t.to_string());
            check(
                "gateway",
                Pass,
                format!(
                    "reachable on 127.0.0.1:{port} (version={ver}, tools={tools}, fs_mode={fs_mode}, root={root})"
                ),
                None,
            )
        }
        Ok(h) => check(
            "gateway",
            Fail,
            format!("gateway returned status='{}' on 127.0.0.1:{port}", h.status),
            Some(format!(
                "Restart the geminix gateway on port {port} (e.g. geminix --root <dir> --port {port} --enable-delegate)."
            )),
        ),
        Err(err) => check(
            "gateway",
            Fail,
            format!("unreachable on 127.0.0.1:{port}: {err}"),
            Some(format!(
                "Start the gateway first: geminix --root <dir> --port {port} --enable-delegate."
            )),
        ),
    }
}

fn existing_cloudflared_config(cloudflared_dir: Option<&Path>) -> Option<&'static str> {
    let dir = cloudflared_dir?;
    ["config.yml", "config.yaml"]
        .into_iter()
        .find(|name| dir.join(name).is_file())
}

fn tunnel_check(
    port: u16,
    tunnel: Option<&TunnelProbe>,
    cloudflared_dir: Option<&Path>,
) -> DoctorCheck {
    match tunnel.filter(|t| t.active) {
        Some(t) => {
            let provider = t.provider.as_deref().unwrap_or("unknown provider");
            let detail = match &t.public_origin {
                Some(origin) => format!("active ({provider}, {origin})"),
                None => format!("active ({provider})"),
            };
            check("tunnel", Pass, detail, None)
        }
        None => {
            let mut hint = format!(
                "Gemini Web requires a public HTTPS tunnel (localhost is not accepted). Start `cloudflared tunnel --url http://127.0.0.1:{port}` or `ngrok http 127.0.0.1:{port}`."
            );
            if let Some(config_name) = existing_cloudflared_config(cloudflared_dir) {
                hint.push_str(&format!(
                    " Note: ~/.cloudflared/{config_name} exists and can conflict with `cloudflared` Quick Tunnels (`--url`); run your named tunnel with `cloudflared tunnel run` or pass `--config /dev/null` for a Quick Tunnel."
                ));
            }
            check(
                "tunnel",
                Warn,
                "no local public HTTPS tunnel detected",
                Some(hint),
            )
        }
    }
}

fn delegate_mode_check(
    skip_cdp: bool,
    gateway_ok: bool,
    health: Option<&HealthResponse>,
) -> DoctorCheck {
    if skip_cdp {
        check("delegate_mode", Skip, "skipped (--skip-cdp)", None)
    } else if !gateway_ok {
        check(
            "delegate_mode",
            Skip,
            "skipped because gateway check failed",
            None,
        )
    } else if health.and_then(|h| h.delegate) == Some(true) {
        check(
            "delegate_mode",
            Pass,
            "enable_delegate=true (get_pending_task & report_task_done active)",
            None,
        )
    } else {
        let allowlist = crate::paths::AppPaths::resolve()
            .map(|paths| paths.allowlist_file().display().to_string())
            .unwrap_or_else(|_| "$XDG_CONFIG_HOME/geminix/allowlist.toml".to_owned());
        check(
            "delegate_mode",
            Fail,
            "delegate mode is disabled on the running gateway",
            Some(format!(
                "Restart the gateway with --enable-delegate (or set enable_delegate = true in {allowlist}), or pass --skip-cdp to check Mode 1 only."
            )),
        )
    }
}

fn cdp_launch_hint_for(cdp_port: u16, profile_dir: Option<&Path>) -> String {
    let profile = profile_dir
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "$XDG_CACHE_HOME/geminix/chrome-profile".to_owned());
    format!(
        "Start Chrome with remote debugging: `geminix browser start --cdp-port {cdp_port}` or manually run `google-chrome --remote-debugging-port={cdp_port} --user-data-dir=\"{profile}\"` (Chrome 136+ requires a dedicated --user-data-dir; use google-chrome-stable, chromium, or chromium-browser if google-chrome is unavailable)."
    )
}

fn cdp_launch_hint(cdp_port: u16, profile_dir: Option<&Path>) -> String {
    if profile_dir.is_some() {
        return cdp_launch_hint_for(cdp_port, profile_dir);
    }
    let resolved = crate::paths::AppPaths::resolve()
        .ok()
        .map(|paths| paths.chrome_profile_dir());
    cdp_launch_hint_for(cdp_port, resolved.as_deref())
}

fn cdp_profile_lock_conflict_hint(cdp_port: u16, profile_dir: Option<&Path>, pid: u32) -> String {
    let profile = profile_dir
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "$XDG_CACHE_HOME/geminix/chrome-profile".to_owned());
    format!(
        "Chrome profile \"{profile}\" is already locked by live PID {pid} without CDP on 127.0.0.1:{cdp_port}; starting Chrome against a locked profile silently hands off via SingletonSocket and ignores --remote-debugging-port={cdp_port}. Close PID {pid} and run `geminix browser start --cdp-port {cdp_port}` (or pass a different `--profile-dir` / `--user-data-dir`)."
    )
}

fn cdp_connection_check(
    opts: &DoctorOptions,
    cdp: Option<&Result<CdpProbeResult, String>>,
    profile_dir: Option<&Path>,
    profile_lock: Option<&ProfileLockStatus>,
) -> DoctorCheck {
    let port = opts.cdp_port;
    let (status, mut detail) = match cdp.filter(|_| !opts.skip_cdp) {
        Some(Ok(cdp)) if cdp.error.is_none() || cdp.page_tabs > 0 || cdp.gemini_tab_found => (
            Pass,
            format!(
                "connected to 127.0.0.1:{port} ({} page tab(s))",
                cdp.page_tabs
            ),
        ),
        Some(Ok(cdp)) => (
            Fail,
            format!(
                "cannot connect to 127.0.0.1:{port}: {}",
                cdp.error.as_deref().unwrap_or("CDP unavailable")
            ),
        ),
        Some(Err(err)) => (Fail, format!("CDP probe failed: {err}")),
        None if opts.skip_cdp => (Skip, "skipped (--skip-cdp)".into()),
        None => (Skip, "CDP connection was not probed".into()),
    };
    let hint = if status == Fail {
        if let Some(ProfileLockStatus::Live { pid, .. }) = profile_lock {
            let profile = profile_dir
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "$XDG_CACHE_HOME/geminix/chrome-profile".to_owned());
            detail.push_str(&format!(
                "; profile \"{profile}\" is locked by live Chrome PID {pid} (SingletonSocket handoff suppresses --remote-debugging-port={port})"
            ));
            Some(cdp_profile_lock_conflict_hint(port, profile_dir, *pid))
        } else {
            Some(cdp_launch_hint(port, profile_dir))
        }
    } else {
        None
    };
    check("cdp_connection", status, detail, hint)
}

fn gemini_tab_check(cdp: &CdpProbeResult) -> DoctorCheck {
    if cdp.gemini_tab_found {
        let detail = cdp.gemini_tab.as_ref().map_or_else(
            || "found".to_owned(),
            |tab| format!("found '{}' ({})", tab.title, tab.url),
        );
        check("gemini_tab", Pass, detail, None)
    } else {
        check(
            "gemini_tab",
            Fail,
            "no gemini.google.com page tab found",
            Some("Open https://gemini.google.com/app in the debug Chrome window.".into()),
        )
    }
}

fn gemini_language_check(probe: &PageProbe) -> DoctorCheck {
    let Some(lang) = probe.page_lang.as_deref().filter(|lang| !lang.is_empty()) else {
        return check(
            "gemini_language",
            Skip,
            "page lang attribute not reported",
            None,
        );
    };
    let lower = lang.to_ascii_lowercase();
    if lower == "en" || lower.starts_with("en-") {
        check(
            "gemini_language",
            Pass,
            format!("page lang='{lang}' (English UI)"),
            None,
        )
    } else {
        check(
            "gemini_language",
            Warn,
            format!("page lang='{lang}' (non-English UI)"),
            Some("Google hides '</> Developer Mode' unless Google Account / Gemini UI language is set to English (United States). Switch language at myaccount.google.com/language and reload Gemini.".into()),
        )
    }
}

fn gemini_login_check(probe: &PageProbe) -> DoctorCheck {
    if probe.rate_limited {
        check(
            "gemini_login",
            Warn,
            "Gemini Web model limit detected",
            Some(format!(
                "Retry after {} seconds.",
                probe
                    .retry_after_sec
                    .unwrap_or(crate::runtime_state::DEFAULT_RETRY_AFTER_SEC)
            )),
        )
    } else if probe.captcha_required {
        check(
            "gemini_login",
            Fail,
            "CAPTCHA prompt detected",
            Some(
                "Complete the verification challenge in the debug Chrome window and retry.".into(),
            ),
        )
    } else if probe.logged_in && !probe.login_redirect {
        check(
            "gemini_login",
            Pass,
            format!("logged in (ready_state={})", probe.ready_state),
            None,
        )
    } else {
        check(
            "gemini_login",
            Fail,
            format!("not signed in (logged_in={}, login_redirect={})", probe.logged_in, probe.login_redirect),
            Some("Sign in to your personal Google account at https://gemini.google.com/app in the debug Chrome profile.".into()),
        )
    }
}

fn gemini_input_check(probe: &PageProbe, login_ok: bool) -> DoctorCheck {
    if !login_ok {
        check(
            "gemini_input",
            Skip,
            "skipped because Gemini login check failed",
            None,
        )
    } else if probe.input_ready {
        let ui_mode = probe.ui_mode.as_deref().unwrap_or("unknown");
        let web_model = probe.web_model.as_deref().unwrap_or("unknown");
        check(
            "gemini_input",
            Pass,
            format!(
                "input_ready=true, ui_mode={ui_mode}, web_model={web_model}, url={}",
                probe.url
            ),
            None,
        )
    } else {
        check(
            "gemini_input",
            Fail,
            format!("input box not ready at {}", probe.url),
            Some("Refresh https://gemini.google.com/app or pass --selectors <path> if Gemini Web DOM changed.".into()),
        )
    }
}

fn append_cdp_checks(
    checks: &mut Vec<DoctorCheck>,
    opts: &DoctorOptions,
    cdp: Option<&Result<CdpProbeResult, String>>,
    profile_dir: Option<&Path>,
    profile_lock: Option<&ProfileLockStatus>,
) {
    let connection = cdp_connection_check(opts, cdp, profile_dir, profile_lock);
    let connected = connection.status == Pass;
    checks.push(connection);
    let Some(Ok(cdp)) = cdp.filter(|_| connected) else {
        let reason = if opts.skip_cdp {
            "skipped (--skip-cdp)"
        } else {
            "skipped because CDP connection is unavailable"
        };
        checks.extend(CDP_CHECKS.map(|name| check(name, Skip, reason, None)));
        return;
    };

    checks.push(gemini_tab_check(cdp));
    if !cdp.gemini_tab_found {
        checks.extend(CDP_CHECKS[1..].iter().map(|name| {
            check(
                name,
                Skip,
                "skipped because gemini.google.com tab was not found",
                None,
            )
        }));
        return;
    }

    match (&cdp.error, &cdp.probe) {
        (Some(err), _) => checks.extend([
            check(
                "gemini_language",
                Skip,
                "skipped because DOM probe failed",
                None,
            ),
            check(
                "gemini_login",
                Fail,
                format!("failed to probe Gemini tab: {err}"),
                Some("Reload https://gemini.google.com/app in Chrome and retry.".into()),
            ),
            check(
                "gemini_input",
                Skip,
                "skipped because DOM probe failed",
                None,
            ),
        ]),
        (None, Some(probe)) => {
            let login = gemini_login_check(probe);
            let input = gemini_input_check(probe, login.status == Pass);
            checks.extend([gemini_language_check(probe), login, input]);
        }
        (None, None) => checks.extend(
            CDP_CHECKS[1..]
                .iter()
                .map(|name| check(name, Skip, "Gemini DOM probe unavailable", None)),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegate::DoctorFormat;

    fn options(skip_cdp: bool) -> DoctorOptions {
        DoctorOptions {
            port: 3006,
            cdp_port: 9222,
            selectors_path: None,
            format: DoctorFormat::Json,
            skip_cdp,
        }
    }

    fn healthy_gateway(delegate: bool) -> Result<HealthResponse, String> {
        Ok(HealthResponse {
            status: "ok".into(),
            version: Some("0.5.1".into()),
            tools: Some(10),
            delegate: Some(delegate),
            redaction: None,
            root: Some("/home/user/repo".into()),
            workspaces: Vec::new(),
            fs_mode: Some("sandbox".into()),
            unrestricted_fs: Some(false),
        })
    }

    fn ready_cdp(lang: Option<&str>) -> CdpProbeResult {
        CdpProbeResult {
            ok: true,
            cdp_port: 9222,
            page_tabs: 1,
            gemini_tab_found: true,
            gemini_tab: None,
            probe: Some(PageProbe {
                url: "https://gemini.google.com/app/abc".into(),
                ready_state: "complete".into(),
                logged_in: true,
                input_ready: true,
                ui_mode: Some("task".into()),
                web_model: Some("Hydrogen".into()),
                page_lang: lang.map(str::to_owned),
                ..Default::default()
            }),
            error: None,
            hint: None,
        }
    }

    fn named_check<'a>(report: &'a DoctorReport, name: &str) -> &'a DoctorCheck {
        report.checks.iter().find(|c| c.name == name).unwrap()
    }

    #[test]
    fn tunnel_absence_warns_without_failing_even_when_cdp_is_skipped() {
        let mut opts = options(true);
        opts.port = 4123;
        let report = build_doctor_report_with_cloudflared_dir(
            &opts,
            healthy_gateway(false),
            None,
            None,
            None,
        );
        assert!(report.ok);
        assert_eq!(named_check(&report, "gateway").status, Pass);
        let tunnel = named_check(&report, "tunnel");
        assert_eq!(tunnel.status, Warn);
        let hint = tunnel.hint.as_deref().unwrap();
        assert!(hint.contains("public HTTPS tunnel"));
        assert!(hint.contains("cloudflared tunnel --url http://127.0.0.1:4123"));
        assert!(hint.contains("ngrok http 127.0.0.1:4123"));
        assert!(!hint.contains("config.yml"));
        assert!(report.checks[2..].iter().all(|check| check.status == Skip));
        assert_eq!(report.next_steps, [tunnel.hint.clone().unwrap()]);
        assert!(
            serde_json::to_value(report)
                .unwrap()
                .get("tunnel")
                .is_none()
        );
    }

    #[test]
    fn tunnel_absence_notes_existing_cloudflared_config_conflict() {
        for filename in ["config.yml", "config.yaml"] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(filename), "tunnel: demo\n").unwrap();
            let report = build_doctor_report_with_cloudflared_dir(
                &options(true),
                healthy_gateway(false),
                None,
                None,
                Some(dir.path()),
            );
            let hint = named_check(&report, "tunnel").hint.as_deref().unwrap();
            assert!(hint.contains("cloudflared tunnel --url http://127.0.0.1:3006"));
            assert!(hint.contains(filename), "{hint}");
            assert!(hint.contains("Quick Tunnel"), "{hint}");
        }
    }

    #[test]
    fn active_tunnel_passes_and_serializes_provider_origin_and_source() {
        let tunnel = TunnelProbe {
            active: true,
            provider: Some("ngrok".into()),
            public_origin: Some("https://test.ngrok-free.app".into()),
            source: Some("ngrok_api".into()),
        };
        let report = build_doctor_report_with_cloudflared_dir(
            &options(true),
            healthy_gateway(false),
            Some(tunnel),
            None,
            None,
        );
        assert!(report.ok);
        let check = named_check(&report, "tunnel");
        assert_eq!(check.status, Pass);
        assert!(check.detail.contains("ngrok"));
        assert!(check.detail.contains("https://test.ngrok-free.app"));
        assert!(report.next_steps.is_empty());
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["tunnel"]["active"], true);
        assert_eq!(json["tunnel"]["provider"], "ngrok");
        assert_eq!(
            json["tunnel"]["public_origin"],
            "https://test.ngrok-free.app"
        );
        assert_eq!(json["tunnel"]["source"], "ngrok_api");
    }

    #[test]
    fn detects_language_without_making_non_english_ui_a_failure() {
        for (lang, expected) in [
            (Some("en-US"), Pass),
            (Some("EN"), Pass),
            (Some("zh-CN"), Warn),
            (Some("english"), Warn),
            (Some(""), Skip),
            (None, Skip),
        ] {
            let report = build_doctor_report_with_cloudflared_dir(
                &options(false),
                healthy_gateway(true),
                None,
                Some(Ok(ready_cdp(lang))),
                None,
            );
            assert!(report.ok);
            let language = named_check(&report, "gemini_language");
            assert_eq!(language.status, expected, "{lang:?}");
            if expected == Warn {
                assert!(
                    language
                        .hint
                        .as_deref()
                        .unwrap()
                        .contains("myaccount.google.com/language")
                );
            }
            let input = named_check(&report, "gemini_input");
            assert_eq!(input.status, Pass);
            assert!(input.detail.contains("ui_mode=task"));
            assert!(input.detail.contains("web_model=Hydrogen"));
        }
    }

    #[test]
    fn skips_language_when_cdp_tab_or_dom_probe_is_unavailable() {
        let mut unreachable = ready_cdp(None);
        unreachable.page_tabs = 0;
        unreachable.gemini_tab_found = false;
        unreachable.probe = None;
        unreachable.error = Some("connection refused".into());
        unreachable.hint = Some("generic launch hint".into());
        let report = build_doctor_report_with_cloudflared_dir(
            &options(false),
            healthy_gateway(true),
            None,
            Some(Ok(unreachable)),
            None,
        );
        assert!(!report.ok);
        assert_eq!(named_check(&report, "gemini_language").status, Skip);
        let connection = named_check(&report, "cdp_connection");
        assert_eq!(connection.status, Fail);
        let hint = connection.hint.as_deref().unwrap();
        assert!(hint.starts_with("Start Chrome with remote debugging:"));
        assert!(hint.contains("geminix browser start --cdp-port 9222"));
        assert!(hint.contains("--remote-debugging-port=9222"));
        assert!(hint.contains("--user-data-dir"));
        assert!(hint.contains("google-chrome --remote-debugging-port"));
        assert!(hint.contains("chromium"));

        let fallback_hint = cdp_launch_hint_for(9222, None);
        assert!(fallback_hint.contains("geminix browser start --cdp-port 9222"));
        assert!(fallback_hint.contains("$XDG_CACHE_HOME/geminix/chrome-profile"));
        assert!(fallback_hint.contains("google-chrome --remote-debugging-port=9222"));

        let mut tab_missing = ready_cdp(None);
        tab_missing.gemini_tab_found = false;
        tab_missing.probe = None;
        let mut dom_error = ready_cdp(None);
        dom_error.probe = None;
        dom_error.error = Some("DOM error".into());
        for cdp in [Ok(tab_missing), Ok(dom_error), Err("CDP error".into())] {
            let report = build_doctor_report_with_cloudflared_dir(
                &options(false),
                healthy_gateway(true),
                None,
                Some(cdp),
                None,
            );
            assert!(!report.ok);
            assert_eq!(named_check(&report, "gemini_language").status, Skip);
        }
    }

    #[test]
    fn cdp_failure_surfaces_live_profile_lock_conflict() {
        let mut unreachable = ready_cdp(None);
        unreachable.page_tabs = 0;
        unreachable.gemini_tab_found = false;
        unreachable.probe = None;
        unreachable.error = Some("connection refused".into());
        let profile = Path::new("/tmp/geminix/chrome-profile");
        let lock = ProfileLockStatus::Live {
            pid: 8842,
            hostname: "dev-box".into(),
            cmdline: Some("/usr/bin/google-chrome".into()),
            socket_active: true,
        };
        let report = build_doctor_report_with_context(
            &options(false),
            healthy_gateway(true),
            None,
            Some(Ok(unreachable)),
            None,
            Some(profile),
            Some(&lock),
        );
        assert!(!report.ok);
        let connection = named_check(&report, "cdp_connection");
        assert_eq!(connection.status, Fail);
        assert!(connection.detail.contains("8842"), "{}", connection.detail);
        assert!(
            connection.detail.contains("/tmp/geminix/chrome-profile"),
            "{}",
            connection.detail
        );
        let hint = connection.hint.as_deref().unwrap();
        assert!(hint.contains("8842"), "{hint}");
        assert!(hint.contains("SingletonSocket"), "{hint}");
        assert!(
            hint.contains("geminix browser start --cdp-port 9222"),
            "{hint}"
        );
    }
}
