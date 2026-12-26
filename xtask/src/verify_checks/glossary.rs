//! Glossary forbidden-synonym enforcement across Gherkin features and Rust doc comments.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;

use crate::collect_files;
pub(super) use crate::domain::GlossaryScope;

use super::syn_helpers::unraw_ident;
use super::xtask_docs::is_markdown_separator_cell;

// Intentionally unanchored inline extractor for single-backtick spans in glossary cells.
static BACKTICK_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"`([^`]*)`").expect("BACKTICK_TOKEN_RE must compile")
});

static RUST_DOC_COMMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^(?:///([^/].*|)|//!(.*))$").expect("RUST_DOC_COMMENT_RE must compile")
});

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

fn parse_glossary_scope_cell(raw: &str) -> Result<GlossaryScope, String> {
    let trimmed = raw.trim_matches('`').trim();
    GlossaryScope::parse(trimmed).map_err(|_| {
        format!(
            "invalid glossary `Scope` `{trimmed}` (expected one of `core`, `runtime`, `adapter-cli`, `plan`, `atlas`, `babl`)"
        )
    })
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

    if repo_root.join("crates/symbiote-runtime/src/domain.rs").is_file() {
        check_glossary_format_version_parity(repo_root)?;
    }

    Ok(())
}

/// Verify that `spec/GLOSSARY.md`'s `FormatVersion` definition stays
/// synchronized with `FormatVersion::CURRENT` in
/// `crates/symbiote-runtime/src/domain.rs`.
pub(super) fn check_glossary_format_version_parity(repo_root: &Path) -> Result<(), String> {
    let domain_path = repo_root.join("crates/symbiote-runtime/src/domain.rs");
    let domain_src = fs::read_to_string(&domain_path)
        .map_err(|err| format!("failed to read `{}`: {err}", domain_path.display()))?;
    let current = extract_format_version_current_from_source(&domain_src).map_err(|err| {
        format!("failed to resolve `FormatVersion::CURRENT` in `{}`: {err}", domain_path.display())
    })?;

    let glossary_path = repo_root.join("spec/GLOSSARY.md");
    let glossary_md = fs::read_to_string(&glossary_path)
        .map_err(|err| format!("failed to read `{}`: {err}", glossary_path.display()))?;
    let definition =
        extract_glossary_term_definition(&glossary_md, "FormatVersion").map_err(|err| {
            format!("invalid `FormatVersion` entry in `{}`: {err}", glossary_path.display())
        })?;

    let backtick_tokens = extract_backtick_tokens(definition);
    let expected_range = format!("0..={current}");
    let expected_current = current.to_string();
    let has_range = backtick_tokens.iter().any(|tok| *tok == expected_range);
    let has_current = backtick_tokens.iter().any(|tok| *tok == expected_current);
    if !has_range || !has_current {
        return Err(format!(
            "`{}` `FormatVersion` row is out of sync with `FormatVersion::CURRENT = {current}` (expected backticked `{expected_range}` and `{expected_current}` in definition `{definition}`)",
            glossary_path.display(),
        ));
    }

    Ok(())
}

fn extract_format_version_current_from_source(source: &str) -> Result<u16, String> {
    let parsed = syn::parse_file(source)
        .map_err(|err| format!("invalid Rust syntax in domain.rs: {err}"))?;
    let mut found: Option<u16> = None;
    for item in &parsed.items {
        let syn::Item::Impl(item_impl) = item else {
            continue;
        };
        if item_impl.trait_.is_some() {
            continue;
        }
        let syn::Type::Path(self_path) = item_impl.self_ty.as_ref() else {
            continue;
        };
        let is_format_version = self_path
            .path
            .segments
            .last()
            .is_some_and(|seg| unraw_ident(&seg.ident) == "FormatVersion");
        if !is_format_version {
            continue;
        }
        for impl_item in &item_impl.items {
            let syn::ImplItem::Const(const_item) = impl_item else {
                continue;
            };
            if unraw_ident(&const_item.ident) != "CURRENT" {
                continue;
            }
            let parsed_val = extract_const_u16_from_expr(&const_item.expr)?;
            if found.replace(parsed_val).is_some() {
                return Err("duplicate `FormatVersion::CURRENT` constant definition".to_owned());
            }
        }
    }
    found.ok_or_else(|| "missing `impl FormatVersion { const CURRENT = ... }`".to_owned())
}

fn extract_const_u16_from_expr(expr: &syn::Expr) -> Result<u16, String> {
    let syn::Expr::Call(call_expr) = expr else {
        return Err("expected call expression for `FormatVersion::CURRENT`".to_owned());
    };
    if let syn::Expr::Path(func_path) = call_expr.func.as_ref()
        && let Some(syn::PathArguments::AngleBracketed(angle_args)) =
            func_path.path.segments.last().map(|seg| &seg.arguments)
    {
        for arg in &angle_args.args {
            if let syn::GenericArgument::Const(syn::Expr::Lit(expr_lit)) = arg
                && let syn::Lit::Int(int_lit) = &expr_lit.lit
            {
                return int_lit
                    .base10_parse::<u16>()
                    .map_err(|err| format!("invalid integer literal in `CURRENT`: {err}"));
            }
        }
    }
    if call_expr.args.len() == 1
        && let Some(syn::Expr::Lit(expr_lit)) = call_expr.args.first()
        && let syn::Lit::Int(int_lit) = &expr_lit.lit
    {
        return int_lit
            .base10_parse::<u16>()
            .map_err(|err| format!("invalid integer literal in `CURRENT`: {err}"));
    }
    Err("unable to extract integer literal from `FormatVersion::CURRENT` initializer".to_owned())
}

fn extract_glossary_term_definition<'a>(
    glossary_md: &'a str,
    target_term: &str,
) -> Result<&'a str, String> {
    let mut header_seen = false;
    for (line_idx, line) in glossary_md.lines().enumerate() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if cells.first().is_some_and(|c| c.eq_ignore_ascii_case("Term")) {
            header_seen = true;
            continue;
        }
        if !header_seen || cells.first().is_some_and(|c| is_markdown_separator_cell(c)) {
            continue;
        }
        if cells.len() < 5 {
            return Err(format!(
                "glossary table row on line {} has {} columns (expected 5)",
                line_idx + 1,
                cells.len(),
            ));
        }
        let canonical = cells[0].trim_matches('`').trim();
        if canonical == target_term {
            return Ok(cells[3]);
        }
    }
    Err(format!("missing `{target_term}` row in glossary table"))
}

fn scopes_for_feature_path(rel_path: &Path) -> &'static [GlossaryScope] {
    match rel_path.file_stem().and_then(|s| s.to_str()) {
        Some("atlas") => &[GlossaryScope::Atlas],
        Some("babl") => &[GlossaryScope::Babl],
        Some("plan") => &[GlossaryScope::Plan],
        Some("runtime" | "sim" | "review" | "watch") => {
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        }
        Some("adapter-llm") => &[GlossaryScope::Runtime],
        Some("adapter-cli") => &[GlossaryScope::AdapterCli, GlossaryScope::Runtime],
        Some("app") => &[GlossaryScope::Runtime, GlossaryScope::Plan, GlossaryScope::Babl],
        _ => &[GlossaryScope::Core],
    }
}

fn scopes_for_source_path(rel_path: &Path) -> &'static [GlossaryScope] {
    let mut comps = rel_path.components().filter_map(|c| c.as_os_str().to_str());
    match (comps.next(), comps.next()) {
        (Some("crates"), Some("symbiote-atlas")) => &[GlossaryScope::Atlas],
        (Some("crates"), Some("symbiote-babl")) => &[GlossaryScope::Babl],
        (Some("crates"), Some("symbiote-plan")) => &[GlossaryScope::Plan],
        (Some("crates"), Some("symbiote-babl-runner" | "symbiote-runtime" | "symbiote-sim")) => {
            &[GlossaryScope::Runtime, GlossaryScope::Babl]
        }
        (Some("crates"), Some("symbiote-adapter-llm" | "symbiote-provider-contract")) => {
            &[GlossaryScope::Runtime]
        }
        (Some("crates"), Some("symbiote-adapter-cli")) => {
            &[GlossaryScope::AdapterCli, GlossaryScope::Runtime]
        }
        (Some("apps"), Some("symbiote")) => {
            &[GlossaryScope::Runtime, GlossaryScope::Plan, GlossaryScope::Babl]
        }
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
        if cells.first().is_some_and(|c| is_markdown_separator_cell(c)) {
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
        let scope = parse_glossary_scope_cell(cells[2])
            .map_err(|err| format!("line {} (`{canonical}`): {err}", line_idx + 1))?;
        let scope_map = map.entry(scope).or_default();
        for synonym in extract_backtick_tokens(cells[4]) {
            let lowered = synonym.to_ascii_lowercase();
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
    BACKTICK_TOKEN_RE
        .captures_iter(cell)
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().trim()))
        .filter(|token| !token.is_empty())
        .collect()
}

fn is_context_sensitive_synonym(word: &str) -> bool {
    CONTEXT_SENSITIVE_SYNONYMS.binary_search(&word).is_ok()
}

pub(super) fn extract_rust_doc_comment_line(line: &str) -> Option<&str> {
    let caps = RUST_DOC_COMMENT_RE.captures(line.trim_start())?;
    caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str())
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

#[cfg(test)]
#[path = "../../tests/property/verify_checks/glossary.rs"]
mod proptests;
