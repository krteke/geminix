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

impl DoctorOptions {
    pub(super) fn build_report(
        &self,
        health_res: Result<HealthResponse, String>,
        tunnel_res: Option<TunnelProbe>,
        cdp_res: Option<Result<CdpProbeResult, String>>,
    ) -> DoctorReport {
        let cloudflared_dir = default_cloudflared_config_dir();
        let profile_dir = crate::paths::AppPaths::resolve()
            .ok()
            .map(|paths| paths.chrome_profile_dir());
        let profile_lock = if !self.skip_cdp && !cdp_is_connected(cdp_res.as_ref()) {
            profile_dir.as_deref().map(inspect_profile_lock)
        } else {
            None
        };
        self.build_report_with_context(
            health_res,
            tunnel_res,
            cdp_res,
            cloudflared_dir.as_deref(),
            profile_dir.as_deref(),
            profile_lock.as_ref(),
        )
    }

    pub(super) fn build_report_with_context(
        &self,
        health_res: Result<HealthResponse, String>,
        tunnel_res: Option<TunnelProbe>,
        cdp_res: Option<Result<CdpProbeResult, String>>,
        cloudflared_dir: Option<&Path>,
        profile_dir: Option<&Path>,
        profile_lock: Option<&ProfileLockStatus>,
    ) -> DoctorReport {
        let gateway = gateway_check(self.port, &health_res);
        let delegate = delegate_mode_check(
            self.skip_cdp,
            gateway.status == Pass,
            health_res.as_ref().ok(),
        );
        let mut checks = vec![
            gateway,
            tunnel_check(self.port, tunnel_res.as_ref(), cloudflared_dir),
            delegate,
        ];
        append_cdp_checks(
            &mut checks,
            self,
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
            port: self.port,
            cdp_port: self.cdp_port,
            skip_cdp: self.skip_cdp,
            gateway: health_res.ok(),
            tunnel: tunnel_res,
            cdp: cdp_res.and_then(Result::ok),
            checks,
            next_steps,
        }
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
        let config_path = crate::paths::AppPaths::resolve()
            .map(|paths| paths.config_file().display().to_string())
            .unwrap_or_else(|_| "$XDG_CONFIG_HOME/geminix/config.toml".to_owned());
        check(
            "delegate_mode",
            Fail,
            "delegate mode is disabled on the running gateway",
            Some(format!(
                "Restart the gateway with --enable-delegate (or set [gateway] enable_delegate = true in {config_path}), or pass --skip-cdp to check Mode 1 only."
            )),
        )
    }
}

pub(super) fn cdp_launch_hint_for(cdp_port: u16, profile_dir: Option<&Path>) -> String {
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
