use std::path::{Component, Path};

use crate::symbols::Symbol;

pub(super) const MAX_CONTEXT_FILES: usize = 16;
pub(super) const MAX_CONTEXT_BUDGET_BYTES: usize = 24 * 1024;
pub(super) const DEFAULT_WHOLE_FILE_MAX_LINES: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ContextTarget {
    WholeFile,
    LineRange { start: usize, end: usize },
    Symbol(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ContextAnchor {
    pub path: String,
    pub target: ContextTarget,
}

pub(super) fn parse_context_anchor(raw: &str) -> Result<ContextAnchor, String> {
    if raw.is_empty() || raw.len() > 512 || raw.chars().any(char::is_control) {
        return Err("context path must be 1..=512 non-control characters".to_owned());
    }

    let (rest, range) = match raw.rsplit_once(':') {
        Some((candidate, suffix))
            if suffix.contains('-')
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'-') =>
        {
            let (start_str, end_str) = suffix
                .split_once('-')
                .ok_or_else(|| "invalid context line range".to_owned())?;
            let start = start_str
                .parse::<usize>()
                .map_err(|_| "invalid context line range start".to_owned())?;
            let end = end_str
                .parse::<usize>()
                .map_err(|_| "invalid context line range end".to_owned())?;
            if start == 0 || end < start {
                return Err("context line ranges must be 1-based with end >= start".to_owned());
            }
            (candidate, Some((start, end)))
        }
        _ => (raw, None),
    };

    let (path, symbol) = match rest.rsplit_once('#') {
        Some((candidate, sym)) => {
            if sym.is_empty() || sym.len() > 128 || sym.chars().any(char::is_control) {
                return Err(
                    "context symbol anchors must be 1..=128 non-control characters".to_owned(),
                );
            }
            (candidate, Some(sym.to_owned()))
        }
        None => (rest, None),
    };

    if range.is_some() && symbol.is_some() {
        return Err("context anchor cannot combine both #symbol and :start-end".to_owned());
    }
    if path.is_empty() {
        return Err("context path cannot be empty".to_owned());
    }
    if Path::new(path)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("context path contains an unsafe component".to_owned());
    }

    let target = match (range, symbol) {
        (Some((start, end)), None) => ContextTarget::LineRange { start, end },
        (None, Some(sym)) => ContextTarget::Symbol(sym),
        _ => ContextTarget::WholeFile,
    };
    Ok(ContextAnchor {
        path: path.to_owned(),
        target,
    })
}

pub(super) fn symbol_matches(candidate: &str, requested: &str) -> bool {
    fn normalize(value: &str) -> String {
        let mut depth = 0usize;
        let mut out = String::with_capacity(value.len());
        for ch in value.trim().chars() {
            match ch {
                '<' => depth += 1,
                '>' if depth > 0 => depth -= 1,
                _ if depth == 0 && !ch.is_whitespace() => out.push(ch),
                _ => {}
            }
        }
        out.replace("::", ".")
    }

    let requested = normalize(requested);
    let candidate = normalize(candidate);
    !requested.is_empty()
        && (candidate == requested
            || (!requested.contains('.')
                && candidate.rsplit('.').next() == Some(requested.as_str())))
}

pub(super) fn unique_symbol<'a>(
    symbols: &'a [Symbol],
    requested: &str,
) -> Result<&'a Symbol, &'static str> {
    let mut matches = symbols
        .iter()
        .filter(|symbol| symbol_matches(&symbol.name, requested));
    let first = matches.next().ok_or("symbol_not_found")?;
    if matches.next().is_some() {
        return Err("symbol_ambiguous");
    }
    Ok(first)
}
