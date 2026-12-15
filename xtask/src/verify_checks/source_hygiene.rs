//! Source hygiene ratchets: personal-path leaks, snapshot error swallowing,
//! and oracle fingerprint sorting checks.

use std::fs;
use std::path::Path;

use crate::collect_files;

use super::rust_lexer::{SimpleToken, tokenize_rust_code};

/// Forbidden personal filesystem prefixes constructed via `concat!` so this
/// detector file itself stays free of literal personal-path substrings.
const FORBIDDEN_PERSONAL_PATH_PREFIXES: &[&str] =
    &[concat!("/", "Users", "/"), concat!("/", "home", "/")];

/// Reject hardcoded macOS and Linux user-home path prefixes across
/// `crates/`, `apps/`, `spec/`, and `xtask/src/` to keep repository artifacts OSS-safe.
pub(crate) fn check_no_personal_paths(repo_root: &Path) -> Result<(), String> {
    for root in ["crates", "apps", "spec", "xtask/src"] {
        let mut files = Vec::new();
        collect_files(&repo_root.join(root), &mut files)?;
        files.sort();
        for file in files {
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            for (line_idx, line) in content.lines().enumerate() {
                if let Some(prefix) = find_personal_path_in_line(line) {
                    return Err(format!(
                        "hardcoded personal path prefix `{prefix}` found in `{}:{}`",
                        file.display(),
                        line_idx + 1,
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(super) fn find_personal_path_in_line(line: &str) -> Option<&'static str> {
    FORBIDDEN_PERSONAL_PATH_PREFIXES.iter().copied().find(|prefix| line.contains(prefix))
}

/// Ban `.load_snapshot().unwrap_or_default()` across `crates/` and `apps/` so
/// storage read errors are never silently replaced with an empty snapshot.
pub(crate) fn check_no_load_snapshot_unwrap_or_default(repo_root: &Path) -> Result<(), String> {
    for root in ["crates", "apps"] {
        let mut files = Vec::new();
        collect_files(&repo_root.join(root), &mut files)?;
        files.sort();
        for file in files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            if let Some(line_num) = find_load_snapshot_unwrap_or_default(&content) {
                return Err(format!(
                    "forbidden `.load_snapshot().unwrap_or_default()` found in `{}:{line_num}`",
                    file.display(),
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn find_load_snapshot_unwrap_or_default(source: &str) -> Option<usize> {
    let tokens = tokenize_rust_code(source);
    for window in tokens.windows(8) {
        let matched = matches!(
            (&window[0].0, &window[1].0, &window[2].0, &window[3].0, &window[4].0, &window[5].0, &window[6].0, &window[7].0),
            (
                SimpleToken::Dot,
                SimpleToken::Ident(m1),
                SimpleToken::LParen,
                SimpleToken::RParen,
                SimpleToken::Dot,
                SimpleToken::Ident(m2),
                SimpleToken::LParen,
                SimpleToken::RParen,
            ) if m1 == "load_snapshot" && m2 == "unwrap_or_default"
        );
        if matched {
            return Some(window[1].1);
        }
    }
    None
}

/// Ban `.sort*()` and `.sort_unstable*()` inside `StateFingerprint::from_view`
/// in `crates/symbiote-sim/src/oracle.rs` so the oracle never masks
/// arrival-order divergence by sorting views.
pub(crate) fn check_no_oracle_fingerprint_sort(repo_root: &Path) -> Result<(), String> {
    let oracle_path = repo_root.join("crates/symbiote-sim/src/oracle.rs");
    let content = fs::read_to_string(&oracle_path)
        .map_err(|err| format!("failed to read `{}`: {err}", oracle_path.display()))?;
    check_no_oracle_fingerprint_sort_in_source(&content)
        .map_err(|err| format!("{err} in `{}`", oracle_path.display()))
}

pub(super) fn check_no_oracle_fingerprint_sort_in_source(source: &str) -> Result<(), String> {
    const FORBIDDEN_SORT_METHODS: &[&str] = &[
        "sort",
        "sort_by",
        "sort_by_key",
        "sort_by_cached_key",
        "sort_unstable",
        "sort_unstable_by",
        "sort_unstable_by_key",
    ];

    let tokens = tokenize_rust_code(source);
    let body_range = find_method_body_tokens(&tokens, "StateFingerprint", "from_view")
        .ok_or_else(|| "could not locate `impl StateFingerprint { fn from_view }`".to_owned())?;

    let body = &tokens[body_range];
    for idx in 0..body.len() {
        if body[idx].0 == SimpleToken::Dot
            && let Some((SimpleToken::Ident(method), line)) = body.get(idx + 1)
            && FORBIDDEN_SORT_METHODS.contains(&method.as_str())
            && matches!(
                body.get(idx + 2).map(|(tok, _)| tok),
                Some(SimpleToken::LParen | SimpleToken::Other)
            )
        {
            return Err(format!(
                "forbidden `.{method}()` inside `StateFingerprint::from_view` at line {line}"
            ));
        }
    }
    Ok(())
}

fn find_method_body_tokens(
    tokens: &[(SimpleToken, usize)],
    impl_type: &str,
    fn_name: &str,
) -> Option<std::ops::Range<usize>> {
    let mut i = 0;
    while i < tokens.len() {
        if matches!(&tokens[i].0, SimpleToken::Ident(kw) if kw == "impl")
            && matches!(tokens.get(i + 1).map(|(t, _)| t), Some(SimpleToken::Ident(ty)) if ty == impl_type)
        {
            let mut j = i + 2;
            while j < tokens.len() && tokens[j].0 != SimpleToken::LBrace {
                j += 1;
            }
            if let Some(impl_end) = find_matching_brace(tokens, j) {
                if let Some(range) = find_fn_body_in_block(tokens, j + 1, impl_end, fn_name) {
                    return Some(range);
                }
                i = impl_end + 1;
                continue;
            }
        }
        i += 1;
    }
    None
}

fn find_fn_body_in_block(
    tokens: &[(SimpleToken, usize)],
    start: usize,
    end: usize,
    fn_name: &str,
) -> Option<std::ops::Range<usize>> {
    let mut depth = 0usize;
    let mut i = start;
    while i < end {
        match &tokens[i].0 {
            SimpleToken::LBrace => depth += 1,
            SimpleToken::RBrace => depth = depth.saturating_sub(1),
            SimpleToken::Ident(kw)
                if depth == 0
                    && kw == "fn"
                    && matches!(tokens.get(i + 1).map(|(t, _)| t), Some(SimpleToken::Ident(name)) if name == fn_name) =>
            {
                let mut j = i + 2;
                while j < end && tokens[j].0 != SimpleToken::LBrace {
                    j += 1;
                }
                if j < end
                    && let Some(body_end) = find_matching_brace(tokens, j)
                {
                    return Some((j + 1)..body_end);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_matching_brace(tokens: &[(SimpleToken, usize)], open_idx: usize) -> Option<usize> {
    if tokens.get(open_idx).map(|(t, _)| t) != Some(&SimpleToken::LBrace) {
        return None;
    }
    let mut depth = 0usize;
    for (idx, (tok, _)) in tokens.iter().enumerate().skip(open_idx) {
        match tok {
            SimpleToken::LBrace => depth += 1,
            SimpleToken::RBrace => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}
