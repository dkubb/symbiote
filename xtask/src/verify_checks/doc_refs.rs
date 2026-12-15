//! Mechanical documentation ratchet verifying that repo-relative paths cited in
//! `docs/*.md`, `spec/*.md`, and `skills/symbiote-sdlc/**/*.md` exist on disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex_lite::Regex;

use crate::collect_files;

use super::xtask_docs::{is_closing_fence, parse_opening_fence};

static LINE_SPEC_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^[0-9][0-9:,-]{0,63}$").expect("LINE_SPEC_SUFFIX_RE must compile")
});

/// Known repository-root path prefixes inspected by [`check_doc_repo_path_references`].
const REPO_ROOT_PREFIXES: &[&str] =
    &["crates/", "apps/", "xtask/", "spec/", "docs/", "skills/", ".github/"];

/// Historical audit snapshot documents whose recorded paths intentionally capture
/// pre-refactor workspace locations.
///
/// `origin_task`: `T-DOC-POST-WAVE5-SYNC-AND-REF-CHECK`.
/// `Revisit when:` `docs/primitive-obsession-audit.md` is retired or regenerated
/// against live workspace paths.
const DOC_REF_HISTORICAL_SNAPSHOT_ALLOWLIST: &[&str] = &["docs/primitive-obsession-audit.md"];

/// Verify that every concrete repo-relative path cited in `docs/*.md`,
/// `spec/*.md`, and `skills/symbiote-sdlc/**/*.md` exists under `repo_root`.
///
/// Inspects inline backtick code spans and relative Markdown link targets that
/// begin with a known repository-root prefix (`crates/`, `apps/`, `xtask/`,
/// `spec/`, `docs/`, `skills/`, `.github/`), skips fenced code blocks and
/// glob/placeholder tokens (`*`, `<`, `>`, `{`, `}`, `...`, `::`), and skips
/// dated historical snapshots listed in [`DOC_REF_HISTORICAL_SNAPSHOT_ALLOWLIST`].
pub(crate) fn check_doc_repo_path_references(repo_root: &Path) -> Result<(), String> {
    let md_files = collect_doc_ref_markdown_files(repo_root)?;
    let mut violations = Vec::new();

    for file in md_files {
        let rel_path = relative_slash_path(repo_root, &file);
        if is_historical_snapshot_allowlisted(&rel_path) {
            continue;
        }
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        collect_missing_repo_path_refs(repo_root, &rel_path, &content, &mut violations);
    }

    if !violations.is_empty() {
        return Err(format!(
            "stale documentation repo-path references:\n  {}",
            violations.join("\n  ")
        ));
    }

    Ok(())
}

fn collect_doc_ref_markdown_files(repo_root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut md_files = Vec::new();

    for top_dir in ["docs", "spec"] {
        let dir = repo_root.join(top_dir);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir)
            .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
        let mut dir_md = Vec::new();
        for entry in entries {
            let entry = entry
                .map_err(|err| format!("failed to read entry in `{}`: {err}", dir.display()))?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("md") {
                dir_md.push(path);
            }
        }
        dir_md.sort();
        md_files.extend(dir_md);
    }

    let sdlc_skill_dir = repo_root.join("skills/symbiote-sdlc");
    if sdlc_skill_dir.is_dir() {
        let mut skill_files = Vec::new();
        collect_files(&sdlc_skill_dir, &mut skill_files)?;
        skill_files.sort();
        for file in skill_files {
            if file.extension().and_then(|ext| ext.to_str()) == Some("md") {
                md_files.push(file);
            }
        }
    }

    Ok(md_files)
}

fn relative_slash_path(repo_root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(repo_root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

fn is_historical_snapshot_allowlisted(rel_path: &str) -> bool {
    DOC_REF_HISTORICAL_SNAPSHOT_ALLOWLIST.contains(&rel_path)
}

fn collect_missing_repo_path_refs(
    repo_root: &Path,
    doc_rel_path: &str,
    content: &str,
    violations: &mut Vec<String>,
) {
    let mut active_fence: Option<(u8, usize)> = None;

    for (line_idx, line) in content.lines().enumerate() {
        if let Some((fence_byte, fence_len)) = active_fence {
            if is_closing_fence(line, fence_byte, fence_len) {
                active_fence = None;
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(line) {
            active_fence = Some(fence);
            continue;
        }

        let line_no = line_idx + 1;
        for candidate in extract_cited_repo_paths_from_line(line) {
            if !repo_root.join(candidate).exists() {
                violations.push(format!(
                    "{doc_rel_path}:{line_no}: cited repo path '{candidate}' does not exist"
                ));
            }
        }
    }
}

fn extract_cited_repo_paths_from_line(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut paths = Vec::new();
    let mut i = 0;

    while i < len {
        if bytes[i] == b'`' {
            let tick_start = i;
            while i < len && bytes[i] == b'`' {
                i += 1;
            }
            let tick_len = i - tick_start;
            let content_start = i;

            let mut j = content_start;
            let mut found_close = None;
            while j < len {
                if bytes[j] != b'`' {
                    j += 1;
                    continue;
                }
                let close_start = j;
                while j < len && bytes[j] == b'`' {
                    j += 1;
                }
                if j - close_start == tick_len {
                    found_close = Some((close_start, j));
                    break;
                }
            }

            if let Some((close_start, close_end)) = found_close {
                let span = line[content_start..close_start].trim();
                if !span.is_empty()
                    && !span.bytes().any(|b| b.is_ascii_whitespace())
                    && let Some(path) = normalize_repo_path_token(span)
                {
                    paths.push(path);
                }
                i = close_end;
            }
            continue;
        }

        if bytes[i] == b']'
            && i + 1 < len
            && bytes[i + 1] == b'('
            && let Some(close_rel) = line[i + 2..].find(')')
        {
            let raw_target = &line[i + 2..i + 2 + close_rel];
            if let Some(target) = normalize_markdown_link_repo_path(raw_target) {
                paths.push(target);
            }
            i = i + 2 + close_rel + 1;
            continue;
        }

        i += 1;
    }

    paths
}

fn normalize_markdown_link_repo_path(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let without_title = if let Some(inner) = trimmed.strip_prefix('<') {
        let (target, _) = inner.split_once('>')?;
        target.trim()
    } else {
        trimmed.split_once(char::is_whitespace).map_or(trimmed, |(head, _)| head)
    };
    if without_title.is_empty()
        || without_title.starts_with('#')
        || without_title.starts_with("http://")
        || without_title.starts_with("https://")
        || without_title.starts_with("mailto:")
        || without_title.starts_with("file://")
    {
        return None;
    }
    let without_query = without_title.split_once('?').map_or(without_title, |(head, _)| head);
    normalize_repo_path_token(without_query)
}

fn normalize_repo_path_token(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if !starts_with_repo_root_prefix(trimmed) || is_glob_or_placeholder(trimmed) {
        return None;
    }
    let without_anchor = trimmed.split_once('#').map_or(trimmed, |(head, _)| head);
    Some(strip_optional_line_suffix(without_anchor))
}

fn starts_with_repo_root_prefix(token: &str) -> bool {
    REPO_ROOT_PREFIXES.iter().any(|prefix| token.starts_with(prefix))
}

fn is_glob_or_placeholder(token: &str) -> bool {
    token.contains('*')
        || token.contains('<')
        || token.contains('>')
        || token.contains('{')
        || token.contains('}')
        || token.contains("...")
        || token.contains("::")
}

fn strip_optional_line_suffix(token: &str) -> &str {
    let Some((path_part, suffix)) = token.split_once(':') else {
        return token;
    };
    if is_line_spec_suffix(suffix) { path_part } else { token }
}

fn is_line_spec_suffix(suffix: &str) -> bool {
    LINE_SPEC_SUFFIX_RE.is_match(suffix)
}

#[cfg(test)]
#[path = "../../tests/unit/doc_refs.rs"]
mod tests;
