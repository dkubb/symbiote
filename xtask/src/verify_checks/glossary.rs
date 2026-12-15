//! Glossary forbidden-synonym enforcement across Gherkin features and Rust doc comments.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use crate::collect_files;

/// Polysemous English verbs or canonical core nouns that appear in `spec/GLOSSARY.md`
/// `Forbidden Synonyms` but still legitimately occur within their own glossary scope
/// (for example `entry` place, `Context` `item`, `ScopeAction` `action`, token `slot`,
/// and verbs `record`/`run`/`stored`).
///
/// `origin_task`: `T-VERIFY-RATCHET` (shrunk from 15 to 9 entries in
/// `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC` by enforcing `spec/GLOSSARY.md`'s
/// `Scope` column, removing `committed`, `dag`, `message`, `prompt`, `request`,
/// and `version`).
/// `Revisit when:` a sentence-level or POS-aware doc checker replaces token
/// matching, or when core prose eliminates the remaining polysemous terms.
pub(super) const CONTEXT_SENSITIVE_SYNONYMS: &[&str] =
    &["action", "entry", "item", "record", "run", "slot", "status", "step", "stored"];

/// Architectural layer scope declared in `spec/GLOSSARY.md`'s `Scope` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum GlossaryScope {
    Core,
    Runtime,
    AdapterCli,
    Plan,
    Atlas,
}

impl GlossaryScope {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim_matches('`').trim() {
            "core" => Ok(Self::Core),
            "runtime" => Ok(Self::Runtime),
            "adapter-cli" => Ok(Self::AdapterCli),
            "plan" => Ok(Self::Plan),
            "atlas" => Ok(Self::Atlas),
            other => Err(format!(
                "invalid glossary `Scope` `{other}` (expected one of `core`, `runtime`, `adapter-cli`, `plan`, `atlas`)"
            )),
        }
    }
}

type ScopedGlossarySynonyms = BTreeMap<GlossaryScope, BTreeMap<String, Vec<String>>>;

/// Enforce the `Scope` and `Forbidden Synonyms` columns from `spec/GLOSSARY.md`
/// across matching `spec/features/*.feature` files and Rust doc comments
/// (`///`, `//!`) in `crates/` and `apps/`.
pub(crate) fn check_glossary_forbidden_synonyms(repo_root: &Path) -> Result<(), String> {
    let glossary_path = repo_root.join("spec/GLOSSARY.md");
    let glossary_md = fs::read_to_string(&glossary_path)
        .map_err(|err| format!("failed to read `{}`: {err}", glossary_path.display()))?;
    let scoped_synonyms = parse_glossary_forbidden_synonyms(&glossary_md)
        .map_err(|err| format!("invalid glossary `{}`: {err}", glossary_path.display()))?;
    if scoped_synonyms.values().all(BTreeMap::is_empty) {
        return Err(format!("no forbidden synonyms parsed from `{}`", glossary_path.display()));
    }

    let mut feature_files = Vec::new();
    collect_files(&repo_root.join("spec/features"), &mut feature_files)?;
    feature_files.sort();
    for file in feature_files {
        if file.extension().and_then(|e| e.to_str()) != Some("feature") {
            continue;
        }
        let rel = file.strip_prefix(repo_root).unwrap_or(&file);
        let active_scopes = scopes_for_feature_path(rel);
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        for (line_idx, line) in content.lines().enumerate() {
            if let Some((synonym, canonical)) =
                find_scoped_glossary_synonym_in_line(line, active_scopes, &scoped_synonyms)
            {
                return Err(format!(
                    "glossary forbidden synonym `{synonym}` (use `{canonical}`) found in `{}:{}`",
                    file.display(),
                    line_idx + 1,
                ));
            }
        }
    }

    for root in ["crates", "apps"] {
        let mut rs_files = Vec::new();
        collect_files(&repo_root.join(root), &mut rs_files)?;
        rs_files.sort();
        for file in rs_files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = file.strip_prefix(repo_root).unwrap_or(&file);
            let active_scopes = scopes_for_source_path(rel);
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            for (line_idx, line) in content.lines().enumerate() {
                let Some(doc_line) = extract_rust_doc_comment_line(line) else {
                    continue;
                };
                if let Some((synonym, canonical)) =
                    find_scoped_glossary_synonym_in_line(doc_line, active_scopes, &scoped_synonyms)
                {
                    return Err(format!(
                        "glossary forbidden synonym `{synonym}` (use `{canonical}`) found in doc comment `{}:{}`",
                        file.display(),
                        line_idx + 1,
                    ));
                }
            }
        }
    }

    Ok(())
}

fn scopes_for_feature_path(rel_path: &Path) -> &'static [GlossaryScope] {
    match rel_path.file_stem().and_then(|s| s.to_str()) {
        Some("atlas") => &[GlossaryScope::Atlas],
        Some("plan") => &[GlossaryScope::Plan],
        Some("runtime" | "sim" | "adapter-llm") => &[GlossaryScope::Runtime],
        Some("adapter-cli") => &[GlossaryScope::AdapterCli, GlossaryScope::Runtime],
        Some("app") => &[GlossaryScope::Runtime, GlossaryScope::Plan],
        _ => &[GlossaryScope::Core],
    }
}

fn scopes_for_source_path(rel_path: &Path) -> &'static [GlossaryScope] {
    let mut comps = rel_path.components().filter_map(|c| c.as_os_str().to_str());
    match (comps.next(), comps.next()) {
        (Some("crates"), Some("symbiote-atlas")) => &[GlossaryScope::Atlas],
        (Some("crates"), Some("symbiote-plan")) => &[GlossaryScope::Plan],
        (
            Some("crates"),
            Some(
                "symbiote-runtime"
                | "symbiote-sim"
                | "symbiote-adapter-llm"
                | "symbiote-provider-contract",
            ),
        ) => &[GlossaryScope::Runtime],
        (Some("crates"), Some("symbiote-adapter-cli")) => {
            &[GlossaryScope::AdapterCli, GlossaryScope::Runtime]
        }
        (Some("apps"), Some("symbiote")) => &[GlossaryScope::Runtime, GlossaryScope::Plan],
        _ => &[GlossaryScope::Core],
    }
}

fn find_scoped_glossary_synonym_in_line(
    line: &str,
    active_scopes: &[GlossaryScope],
    scoped_synonyms: &ScopedGlossarySynonyms,
) -> Option<(String, String)> {
    for scope in active_scopes {
        if let Some(synonyms) = scoped_synonyms.get(scope)
            && let Some(found) = find_glossary_synonym_in_line(line, synonyms)
        {
            return Some(found);
        }
    }
    None
}

/// Parse `Scope -> (synonym -> canonical_terms)` directly from `spec/GLOSSARY.md`.
///
/// Fails closed if the `Scope` column header is missing, any row declares an
/// unknown `Scope`, or any canonical `Term` is duplicated.
pub(super) fn parse_glossary_forbidden_synonyms(
    glossary_md: &str,
) -> Result<ScopedGlossarySynonyms, String> {
    let mut map: ScopedGlossarySynonyms = BTreeMap::new();
    let mut seen_terms: BTreeSet<String> = BTreeSet::new();
    let mut header_seen = false;
    for (line_idx, line) in glossary_md.lines().enumerate() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if cells.first().is_some_and(|c| c.eq_ignore_ascii_case("Term")) {
            if cells.len() < 5 || !cells[2].eq_ignore_ascii_case("Scope") {
                return Err(format!(
                    "glossary table header on line {} must declare `| Term | Role | Scope | Definition | Forbidden Synonyms |`",
                    line_idx + 1,
                ));
            }
            header_seen = true;
            continue;
        }
        if cells.first().is_some_and(|c| {
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch.is_ascii_whitespace())
        }) {
            continue;
        }
        if !header_seen {
            return Err(format!(
                "glossary table row on line {} appeared before a valid header with a `Scope` column",
                line_idx + 1,
            ));
        }
        if cells.len() < 5 {
            return Err(format!(
                "glossary table row on line {} has {} columns (expected 5)",
                line_idx + 1,
                cells.len(),
            ));
        }
        let canonical = cells[0].trim_matches('`').trim();
        if canonical.is_empty() {
            return Err(format!("glossary table row on line {} has an empty `Term`", line_idx + 1));
        }
        if !seen_terms.insert(canonical.to_owned()) {
            return Err(format!(
                "duplicate canonical glossary term `{canonical}` on line {}",
                line_idx + 1,
            ));
        }
        let scope = GlossaryScope::parse(cells[2])
            .map_err(|err| format!("line {} (`{canonical}`): {err}", line_idx + 1))?;
        let scope_map = map.entry(scope).or_default();
        for synonym in extract_backtick_tokens(cells[4]) {
            let lowered = synonym.to_ascii_lowercase();
            if lowered.is_empty() {
                continue;
            }
            let entry = scope_map.entry(lowered).or_default();
            if !entry.iter().any(|existing| existing == canonical) {
                entry.push(canonical.to_owned());
            }
        }
    }
    if !header_seen {
        return Err("missing glossary table header with `Scope` column".to_owned());
    }
    Ok(map)
}

pub(super) fn extract_backtick_tokens(cell: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut rest = cell;
    while let Some(start) = rest.find('`') {
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('`') else {
            break;
        };
        let token = after_start[..end].trim();
        if !token.is_empty() {
            tokens.push(token);
        }
        rest = &after_start[end + 1..];
    }
    tokens
}

fn is_context_sensitive_synonym(word: &str) -> bool {
    CONTEXT_SENSITIVE_SYNONYMS.binary_search(&word).is_ok()
}

pub(super) fn extract_rust_doc_comment_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("///") {
        if rest.starts_with('/') {
            return None;
        }
        return Some(rest);
    }
    trimmed.strip_prefix("//!")
}

pub(super) fn find_glossary_synonym_in_line(
    line: &str,
    synonyms: &BTreeMap<String, Vec<String>>,
) -> Option<(String, String)> {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for (synonym, canonical_terms) in synonyms {
        if is_context_sensitive_synonym(synonym) {
            continue;
        }
        let nlen = synonym.len();
        for (idx, _) in lower.match_indices(synonym.as_str()) {
            let prev_ok = idx == 0 || !is_word_or_hyphen_char(bytes[idx - 1]);
            let next_idx = idx + nlen;
            let next_ok = next_idx == bytes.len() || !is_word_or_hyphen_char(bytes[next_idx]);
            if !prev_ok || !next_ok {
                continue;
            }
            let before = &lower[..idx];
            let after = &lower[next_idx..];
            if before.ends_with("::") || before.ends_with('.') || after.starts_with("::") {
                continue;
            }
            return Some((synonym.clone(), canonical_terms.join(" / ")));
        }
    }
    None
}

pub(super) const fn is_word_or_hyphen_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}
