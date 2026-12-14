//! Mechanical SDLC ratchet checks invoked by `cargo xtask verify`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::ext::IdentExt as _;
use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};
use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser};
use yaml_rust2::scanner::Marker;
use yaml_rust2::{Yaml, YamlLoader};

use crate::collect_files;

/// Polysemous English verbs or canonical core nouns that appear in `spec/GLOSSARY.md`
/// `Forbidden Synonyms` but still legitimately occur within their own glossary scope
/// (for example `entry` place, `Context` `item`, `ScopeAction` `action`, token `slot`,
/// and verbs `record`/`run`/`stored`).
///
/// Motivating task: `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC` (shrunk from 15 to 9 entries
/// by enforcing `spec/GLOSSARY.md`'s `Scope` column, removing `committed`, `dag`,
/// `message`, `prompt`, `request`, and `version`).
/// Revisit when: a sentence-level or POS-aware doc checker replaces token matching,
/// or when core prose eliminates the remaining polysemous terms.
const CONTEXT_SENSITIVE_SYNONYMS: &[&str] =
    &["action", "entry", "item", "record", "run", "slot", "status", "step", "stored"];

/// Architectural layer scope declared in `spec/GLOSSARY.md`'s `Scope` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GlossaryScope {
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

/// Forbidden personal filesystem prefixes constructed via `concat!` so this
/// detector file itself stays free of literal personal-path substrings.
const FORBIDDEN_PERSONAL_PATH_PREFIXES: &[&str] =
    &[concat!("/", "Users", "/"), concat!("/", "home", "/")];

/// Inherited-debt allow-list of workspace packages using `#[verin::...]` macros
/// that have not yet enabled `[package.metadata.verus] verify = true`.
///
/// This list is a shrinking ratchet: any new unverified `verin` crate fails
/// `cargo xtask verify`, and any allow-listed crate that enables Verus (or stops
/// using `#[verin::...]` macros) fails until its stale entry is removed here.
const UNVERIFIED_VERIN_CRATE_ALLOWLIST: &[&str] = &["apps/symbiote", "crates/symbiote-adapter-llm"];

/// Run all mechanical SDLC ratchet checks against `repo_root`.
pub(crate) fn run_all(repo_root: &Path) -> Result<(), String> {
    check_glossary_forbidden_synonyms(repo_root)?;
    check_no_personal_paths(repo_root)?;
    check_tests_before_proptests(repo_root)?;
    check_verus_feature_forwarding(repo_root)?;
    check_verin_crates_enable_verus(repo_root)?;
    check_no_load_snapshot_unwrap_or_default(repo_root)?;
    check_no_oracle_fingerprint_sort(repo_root)?;
    check_skills_artifacts(repo_root)?;
    check_gherkin_scenario_tag_parity(repo_root)?;
    check_gherkin_no_implementation_leakage(repo_root)?;
    check_generic_json_schema_id(repo_root)?;
    check_github_workflows_pinned(repo_root)?;
    check_verin_pin_parity(repo_root)?;
    check_port_parity(repo_root)?;
    check_architecture_doc_parity(repo_root)?;
    check_crate_tier_dependencies(repo_root)?;
    check_composition_root_isolation(repo_root)?;
    check_xtask_command_doc_parity(repo_root)?;
    check_plan_yaml_provenance(repo_root)?;
    Ok(())
}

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
        (Some("crates"), Some("symbiote-runtime" | "symbiote-sim" | "symbiote-adapter-llm")) => {
            &[GlossaryScope::Runtime]
        }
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
fn parse_glossary_forbidden_synonyms(glossary_md: &str) -> Result<ScopedGlossarySynonyms, String> {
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

fn extract_backtick_tokens(cell: &str) -> Vec<&str> {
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

fn extract_rust_doc_comment_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("///") {
        if rest.starts_with('/') {
            return None;
        }
        return Some(rest);
    }
    trimmed.strip_prefix("//!")
}

fn find_glossary_synonym_in_line(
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

const fn is_word_or_hyphen_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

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

fn find_personal_path_in_line(line: &str) -> Option<&'static str> {
    FORBIDDEN_PERSONAL_PATH_PREFIXES.iter().copied().find(|prefix| line.contains(prefix))
}

/// Enforce `gates.md` §4: whenever a Rust file or module defines both `mod tests`
/// and `mod proptests` at the same lexical nesting level, `mod tests` must appear
/// before `mod proptests`.
pub(crate) fn check_tests_before_proptests(repo_root: &Path) -> Result<(), String> {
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
            if let Err((proptests_line, tests_line)) =
                check_tests_before_proptests_in_source(&content)
            {
                return Err(format!(
                    "RTI module ordering violation in `{}`: `mod proptests` (line {proptests_line}) appears before `mod tests` (line {tests_line})",
                    file.display(),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum TestModKind {
    Tests,
    Proptests,
}

#[derive(Default)]
struct BraceScope {
    proptests_line: Option<usize>,
}

fn check_tests_before_proptests_in_source(source: &str) -> Result<(), (usize, usize)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut scopes = vec![BraceScope::default()];
    let mut expect_mod_name = false;
    let mut pending_mod: Option<(TestModKind, usize)> = None;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }

        if let Some((next_i, added_lines)) = try_skip_comment(bytes, i) {
            i = next_i;
            line += added_lines;
            continue;
        }

        if let Some((next_i, added_lines)) = try_skip_literal_or_raw_ident(source, i) {
            i = next_i;
            line += added_lines;
            expect_mod_name = false;
            pending_mod = None;
            continue;
        }

        if b == b'{' {
            if let Some((kind, mod_line)) = pending_mod.take() {
                record_test_mod(scopes.last_mut(), kind, mod_line)?;
            }
            scopes.push(BraceScope::default());
            expect_mod_name = false;
            i += 1;
            continue;
        }

        if b == b';' {
            if let Some((kind, mod_line)) = pending_mod.take() {
                record_test_mod(scopes.last_mut(), kind, mod_line)?;
            }
            expect_mod_name = false;
            i += 1;
            continue;
        }

        if b == b'}' {
            if scopes.len() > 1 {
                scopes.pop();
            }
            expect_mod_name = false;
            pending_mod = None;
            i += 1;
            continue;
        }

        if is_ident_start(b) {
            let start = i;
            let ident_line = line;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &source[start..i];
            if expect_mod_name {
                pending_mod = match ident {
                    "tests" => Some((TestModKind::Tests, ident_line)),
                    "proptests" => Some((TestModKind::Proptests, ident_line)),
                    _ => None,
                };
                expect_mod_name = false;
            } else if ident == "mod" {
                expect_mod_name = true;
                pending_mod = None;
            } else {
                pending_mod = None;
            }
            continue;
        }

        expect_mod_name = false;
        pending_mod = None;
        i += 1;
    }

    Ok(())
}

fn try_skip_comment(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    if bytes[start] != b'/' || start + 1 >= len {
        return None;
    }
    if bytes[start + 1] == b'/' {
        let mut i = start + 2;
        while i < len && bytes[i] != b'\n' {
            i += 1;
        }
        return Some((i, 0));
    }
    if bytes[start + 1] == b'*' {
        let mut i = start + 2;
        let mut depth = 1usize;
        let mut added_lines = 0usize;
        while i < len && depth > 0 {
            if bytes[i] == b'\n' {
                added_lines += 1;
                i += 1;
            } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                depth += 1;
                i += 2;
            } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
        }
        return Some((i, added_lines));
    }
    None
}

fn try_skip_literal_or_raw_ident(source: &str, start: usize) -> Option<(usize, usize)> {
    let bytes = source.as_bytes();
    if bytes[start] == b'"' {
        return Some(skip_quoted_string(bytes, start + 1));
    }
    if bytes[start] == b'\'' {
        return Some((try_skip_char_literal(source, start).unwrap_or(start + 1), 0));
    }
    try_skip_prefixed_literal_or_raw_ident(source, start)
}

fn record_test_mod(
    scope: Option<&mut BraceScope>,
    kind: TestModKind,
    mod_line: usize,
) -> Result<(), (usize, usize)> {
    let Some(scope) = scope else {
        return Ok(());
    };
    match kind {
        TestModKind::Tests => {
            if let Some(proptests_line) = scope.proptests_line {
                return Err((proptests_line, mod_line));
            }
        }
        TestModKind::Proptests => {
            if scope.proptests_line.is_none() {
                scope.proptests_line = Some(mod_line);
            }
        }
    }
    Ok(())
}

const fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn try_skip_prefixed_literal_or_raw_ident(source: &str, start: usize) -> Option<(usize, usize)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let b = bytes[start];

    // `b"..."` or `c"..."`
    if (b == b'b' || b == b'c') && start + 1 < len && bytes[start + 1] == b'"' {
        return Some(skip_quoted_string(bytes, start + 2));
    }
    // `b'...'`
    if b == b'b'
        && start + 1 < len
        && bytes[start + 1] == b'\''
        && let Some(next_i) = try_skip_char_literal(source, start + 1)
    {
        return Some((next_i, 0));
    }

    // Raw string prefix: `r`, `br`, or `cr` followed by `#*"`.
    let raw_after = if b == b'r' {
        Some(start + 1)
    } else if (b == b'b' || b == b'c') && start + 1 < len && bytes[start + 1] == b'r' {
        Some(start + 2)
    } else {
        None
    };

    if let Some(mut j) = raw_after {
        let mut hashes = 0usize;
        while j < len && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < len && bytes[j] == b'"' {
            return Some(skip_raw_string(bytes, j + 1, hashes));
        }
        // Raw identifier `r#ident` (never a `mod` keyword).
        if b == b'r' && hashes == 1 && j < len && is_ident_start(bytes[j]) {
            j += 1;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            return Some((j, 0));
        }
    }

    None
}

fn skip_quoted_string(bytes: &[u8], mut i: usize) -> (usize, usize) {
    let len = bytes.len();
    let mut added_lines = 0usize;
    while i < len {
        match bytes[i] {
            b'\\' => {
                if i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        added_lines += 1;
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'"' => return (i + 1, added_lines),
            b'\n' => {
                added_lines += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    (i, added_lines)
}

fn skip_raw_string(bytes: &[u8], mut i: usize, hashes: usize) -> (usize, usize) {
    let len = bytes.len();
    let mut added_lines = 0usize;
    while i < len {
        if bytes[i] == b'\n' {
            added_lines += 1;
            i += 1;
        } else if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && i + 1 + matched < len && bytes[i + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return (i + 1 + hashes, added_lines);
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    (i, added_lines)
}

fn try_skip_char_literal(source: &str, quote_idx: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    if quote_idx + 2 >= len {
        return None;
    }
    if bytes[quote_idx + 1] == b'\\' {
        let mut i = quote_idx + 2;
        if i < len && bytes[i] != b'\n' {
            i += 1;
        }
        while i < len && bytes[i] != b'\n' {
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    let ch = source[quote_idx + 1..].chars().next()?;
    let closing = quote_idx + 1 + ch.len_utf8();
    if ch != '\n' && ch != '\'' && closing < len && bytes[closing] == b'\'' {
        Some(closing + 1)
    } else {
        None
    }
}

/// Verify that every crate under `crates/` or `apps/` declaring
/// `[package.metadata.verus] verify = true` forwards `"<dep>/verus"` in its
/// `[features]` `verus = [...]` list for `verin` and every normal workspace
/// `symbiote-*` dependency that also declares `verify = true`, resolving
/// `{ workspace = true }` entries against root `[workspace.dependencies]`.
pub(crate) fn check_verus_feature_forwarding(repo_root: &Path) -> Result<(), String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let root_toml = fs::read_to_string(&root_manifest)
        .map_err(|err| format!("failed to read `{}`: {err}", root_manifest.display()))?;
    let root_table: toml::Table = toml::from_str(&root_toml)
        .map_err(|err| format!("failed to parse `{}`: {err}", root_manifest.display()))?;
    let workspace_deps = crate::parse_workspace_dependencies(&root_toml)?;
    let manifest_paths = discover_workspace_member_manifests(repo_root, &root_table)?;

    let mut manifests = Vec::new();
    let mut verified_crates: BTreeSet<String> =
        VERIN_PACKAGES.iter().map(|pkg| (*pkg).to_owned()).collect();
    for manifest_path in manifest_paths {
        let content = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let parsed = parse_crate_verus_manifest(&content, &workspace_deps)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        if parsed.verus_verified {
            verified_crates.insert(parsed.package_name.clone());
        }
        manifests.push((manifest_path, parsed));
    }

    for (manifest_path, parsed) in manifests {
        if !parsed.verus_verified {
            continue;
        }
        for (dep_key, dep_pkg, from_verin_git) in &parsed.verus_candidate_deps {
            if !*from_verin_git && !verified_crates.contains(dep_pkg) {
                continue;
            }
            let expected = format!("{dep_key}/verus");
            let expected_optional = format!("{dep_key}?/verus");
            let forwarded = parsed.verus_feature_entries.as_ref().is_some_and(|entries| {
                entries.iter().any(|entry| entry == &expected || entry == &expected_optional)
            });
            if !forwarded {
                return Err(format!(
                    "Verus crate `{}` ({}) depends on Verus-verified `{dep_pkg}` but `[features] verus` does not include `\"{expected}\"`",
                    parsed.package_name,
                    manifest_path.display(),
                ));
            }
        }
    }

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct CrateVerusManifest {
    package_name: String,
    verus_verified: bool,
    verus_candidate_deps: Vec<(String, String, bool)>,
    verus_feature_entries: Option<Vec<String>>,
}

fn resolve_dep_package_from_spec(
    dep_key: &str,
    dep_val: &toml::Value,
    workspace_deps: &toml::Table,
    allow_workspace_lookup: bool,
) -> String {
    if let Some(spec) = dep_val.as_table() {
        if let Some(pkg) = spec.get("package").and_then(toml::Value::as_str) {
            return pkg.to_owned();
        }
        if allow_workspace_lookup
            && spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
            && let Some(ws_val) = workspace_deps.get(dep_key)
        {
            return resolve_dep_package_from_spec(dep_key, ws_val, workspace_deps, false);
        }
    }
    dep_key.to_owned()
}

fn dep_uses_verin_git_url(
    dep_key: &str,
    dep_val: &toml::Value,
    workspace_deps: &toml::Table,
    allow_workspace_lookup: bool,
) -> bool {
    let Some(spec) = dep_val.as_table() else {
        return false;
    };
    if spec.get("git").and_then(toml::Value::as_str).is_some_and(is_verin_git_url) {
        return true;
    }
    if allow_workspace_lookup
        && spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
        && let Some(ws_val) = workspace_deps.get(dep_key)
    {
        return dep_uses_verin_git_url(dep_key, ws_val, workspace_deps, false);
    }
    false
}

fn collect_verus_candidate_deps(
    table: &toml::Table,
    workspace_deps: &toml::Table,
    out: &mut Vec<(String, String, bool)>,
) {
    let Some(deps) = table.get("dependencies").and_then(toml::Value::as_table) else {
        return;
    };
    for (dep_key, dep_val) in deps {
        let pkg = resolve_dep_package_from_spec(dep_key, dep_val, workspace_deps, true);
        let from_verin_git = dep_uses_verin_git_url(dep_key, dep_val, workspace_deps, true);
        if is_verin_package_name(&pkg) || pkg.starts_with("symbiote-") || from_verin_git {
            out.push((dep_key.clone(), pkg, from_verin_git));
        }
    }
}

fn parse_crate_verus_manifest(
    cargo_toml: &str,
    workspace_deps: &toml::Table,
) -> Result<CrateVerusManifest, String> {
    let parsed: toml::Table =
        toml::from_str(cargo_toml).map_err(|err| format!("invalid Cargo.toml: {err}"))?;
    let package = parsed.get("package").and_then(toml::Value::as_table);
    let package_name = package
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "missing `[package] name` in manifest".to_owned())?;
    let verus_verified = package
        .and_then(|pkg| pkg.get("metadata"))
        .and_then(toml::Value::as_table)
        .and_then(|meta| meta.get("verus"))
        .and_then(toml::Value::as_table)
        .and_then(|verus| verus.get("verify"))
        .and_then(toml::Value::as_bool)
        == Some(true);
    let verus_feature_entries = parsed
        .get("features")
        .and_then(toml::Value::as_table)
        .and_then(|features| features.get("verus"))
        .and_then(toml::Value::as_array)
        .map(|items| {
            items.iter().filter_map(|val| val.as_str().map(str::to_owned)).collect::<Vec<String>>()
        });

    let mut verus_candidate_deps = Vec::new();
    collect_verus_candidate_deps(&parsed, workspace_deps, &mut verus_candidate_deps);
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                collect_verus_candidate_deps(target_tbl, workspace_deps, &mut verus_candidate_deps);
            }
        }
    }

    Ok(CrateVerusManifest {
        package_name,
        verus_verified,
        verus_candidate_deps,
        verus_feature_entries,
    })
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum SimpleToken {
    Dot,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Ident(String),
    Other,
}

fn tokenize_rust_code(source: &str) -> Vec<(SimpleToken, usize)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut line = 1usize;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }
        if let Some((next_i, added_lines)) = try_skip_comment(bytes, i) {
            i = next_i;
            line += added_lines;
            continue;
        }
        if let Some((next_i, added_lines)) = try_skip_literal_or_raw_ident(source, i) {
            tokens.push((SimpleToken::Other, line));
            i = next_i;
            line += added_lines;
            continue;
        }
        match b {
            b'.' => {
                tokens.push((SimpleToken::Dot, line));
                i += 1;
            }
            b'(' => {
                tokens.push((SimpleToken::LParen, line));
                i += 1;
            }
            b')' => {
                tokens.push((SimpleToken::RParen, line));
                i += 1;
            }
            b'{' => {
                tokens.push((SimpleToken::LBrace, line));
                i += 1;
            }
            b'}' => {
                tokens.push((SimpleToken::RBrace, line));
                i += 1;
            }
            _ if is_ident_start(b) => {
                let start = i;
                let ident_line = line;
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push((SimpleToken::Ident(source[start..i].to_owned()), ident_line));
            }
            _ => {
                tokens.push((SimpleToken::Other, line));
                i += 1;
            }
        }
    }

    tokens
}

fn find_load_snapshot_unwrap_or_default(source: &str) -> Option<usize> {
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

fn check_no_oracle_fingerprint_sort_in_source(source: &str) -> Result<(), String> {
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

/// Verify repository-local `skills/` artifacts:
/// - every skill directory name starts with `symbiote-`,
/// - every `skills/*/SKILL.md` declares valid YAML frontmatter with matching `name`
///   and non-empty `description`,
/// - every skill is listed in `skills/README.md` when present, and
/// - every local relative Markdown link inside `skills/` resolves to an existing file.
pub(crate) fn check_skills_artifacts(repo_root: &Path) -> Result<(), String> {
    let skills_dir = repo_root.join("skills");
    if !skills_dir.is_dir() {
        return Err(format!("missing skills directory `{}`", skills_dir.display()));
    }

    let readme_path = skills_dir.join("README.md");
    let readme_content = if readme_path.is_file() {
        Some(
            fs::read_to_string(&readme_path)
                .map_err(|err| format!("failed to read `{}`: {err}", readme_path.display()))?,
        )
    } else {
        None
    };

    let mut subdirs = Vec::new();
    let entries = fs::read_dir(&skills_dir)
        .map_err(|err| format!("failed to read `{}`: {err}", skills_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read skills entry: {err}"))?;
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.sort();

    for subdir in subdirs {
        let dir_name = subdir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("non-UTF-8 skill directory `{}`", subdir.display()))?;
        if !dir_name.starts_with("symbiote-")
            || !dir_name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!(
                "skill directory `{dir_name}` must start with `symbiote-` and use lowercase hyphenated names"
            ));
        }

        let skill_md = subdir.join("SKILL.md");
        if !skill_md.is_file() {
            return Err(format!(
                "skill directory `{dir_name}` is missing `{}`",
                skill_md.display()
            ));
        }
        let content = fs::read_to_string(&skill_md)
            .map_err(|err| format!("failed to read `{}`: {err}", skill_md.display()))?;
        let frontmatter = parse_skill_frontmatter(&content)
            .map_err(|err| format!("invalid frontmatter in `{}`: {err}", skill_md.display()))?;
        if frontmatter.name != dir_name {
            return Err(format!(
                "skill frontmatter `name: {}` does not match directory `{dir_name}` in `{}`",
                frontmatter.name,
                skill_md.display(),
            ));
        }
        if let Some(readme) = &readme_content {
            let expected_entry = format!("{dir_name}/SKILL.md");
            if !readme.contains(&expected_entry) {
                return Err(format!(
                    "skill `{dir_name}` (`{expected_entry}`) is missing from `{}`",
                    readme_path.display(),
                ));
            }
        }
    }

    let mut md_files = Vec::new();
    collect_files(&skills_dir, &mut md_files)?;
    md_files.sort();
    for md_file in md_files {
        if md_file.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let content = fs::read_to_string(&md_file)
            .map_err(|err| format!("failed to read `{}`: {err}", md_file.display()))?;
        let base_dir = md_file.parent().ok_or_else(|| {
            format!("markdown file `{}` has no parent directory", md_file.display())
        })?;
        for (line_num, target) in extract_relative_markdown_links(&content) {
            let resolved = base_dir.join(&target);
            if !resolved.exists() {
                return Err(format!(
                    "broken relative link `{target}` in `{}:{line_num}` (resolved `{}`)",
                    md_file.display(),
                    resolved.display(),
                ));
            }
        }
    }

    Ok(())
}

/// Enforce that every workspace crate or app defining `#[verin::domain]`,
/// `#[verin::model]`, or `#[verin::closed_set]` enables Verus verification
/// (`[package.metadata.verus] verify = true`), using a shrinking allow-list for
/// inherited debt and failing when any allow-list entry becomes stale.
pub(crate) fn check_verin_crates_enable_verus(repo_root: &Path) -> Result<(), String> {
    check_verin_crates_enable_verus_with_allowlist(repo_root, UNVERIFIED_VERIN_CRATE_ALLOWLIST)
}

fn check_verin_crates_enable_verus_with_allowlist(
    repo_root: &Path,
    allowlist: &[&str],
) -> Result<(), String> {
    let allowlist_set: BTreeSet<&str> = allowlist.iter().copied().collect();
    let mut observed_debt = BTreeSet::new();

    for root in ["crates", "apps"] {
        let root_dir = repo_root.join(root);
        if !root_dir.is_dir() {
            continue;
        }
        let mut pkg_dirs = Vec::new();
        let entries = fs::read_dir(&root_dir)
            .map_err(|err| format!("failed to read `{}`: {err}", root_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read package entry: {err}"))?;
            let path = entry.path();
            if path.is_dir() && path.join("Cargo.toml").is_file() {
                pkg_dirs.push(path);
            }
        }
        pkg_dirs.sort();

        for pkg_dir in pkg_dirs {
            let Some(dir_name) = pkg_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let rel_key = format!("{root}/{dir_name}");
            let src_dir = pkg_dir.join("src");
            let uses_verin = crate_src_uses_verin_macros(&src_dir)?;

            if !uses_verin {
                continue;
            }

            let manifest_path = pkg_dir.join("Cargo.toml");
            let manifest_content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            let parsed = parse_crate_verus_manifest(&manifest_content, &toml::Table::new())
                .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;

            if !parsed.verus_verified {
                if allowlist_set.contains(rel_key.as_str()) {
                    observed_debt.insert(rel_key);
                } else {
                    return Err(format!(
                        "`{rel_key}` defines `#[verin::...]` types without `[package.metadata.verus] verify = true` in `{}`",
                        manifest_path.display(),
                    ));
                }
            }
        }
    }

    for &allowed in allowlist {
        if !observed_debt.contains(allowed) {
            return Err(format!(
                "stale UNVERIFIED_VERIN_CRATE_ALLOWLIST entry `{allowed}`: remove it from `xtask/src/verify_checks.rs` to tighten the ratchet"
            ));
        }
    }

    Ok(())
}

const VERIN_ATTR_MACROS: &[&str] = &["domain", "model", "closed_set"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct SynUseBinding {
    leading_colon: bool,
    path: Vec<String>,
    local_name: Option<String>,
    is_exported: bool,
}

fn unraw_ident(ident: &syn::Ident) -> String {
    ident.unraw().to_string()
}

fn flatten_syn_use_tree(
    tree: &syn::UseTree,
    leading_colon: bool,
    is_exported: bool,
    prefix: &[String],
    out: &mut Vec<SynUseBinding>,
) {
    match tree {
        syn::UseTree::Path(path_node) => {
            let mut next = prefix.to_vec();
            next.push(unraw_ident(&path_node.ident));
            flatten_syn_use_tree(&path_node.tree, leading_colon, is_exported, &next, out);
        }
        syn::UseTree::Name(name_node) => {
            let seg = unraw_ident(&name_node.ident);
            let mut full = prefix.to_vec();
            if seg != "self" {
                full.push(seg);
            }
            if let Some(last) = full.last().cloned() {
                out.push(SynUseBinding {
                    leading_colon,
                    path: full,
                    local_name: Some(last),
                    is_exported,
                });
            }
        }
        syn::UseTree::Rename(rename_node) => {
            let alias = unraw_ident(&rename_node.rename);
            if alias == "_" {
                return;
            }
            let seg = unraw_ident(&rename_node.ident);
            let mut full = prefix.to_vec();
            if seg != "self" {
                full.push(seg);
            }
            if !full.is_empty() {
                out.push(SynUseBinding {
                    leading_colon,
                    path: full,
                    local_name: Some(alias),
                    is_exported,
                });
            }
        }
        syn::UseTree::Glob(_) => {
            out.push(SynUseBinding {
                leading_colon,
                path: prefix.to_vec(),
                local_name: None,
                is_exported,
            });
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                flatten_syn_use_tree(item, leading_colon, is_exported, prefix, out);
            }
        }
    }
}

fn collect_item_use_bindings<'a>(
    items: impl IntoIterator<Item = &'a syn::Item>,
) -> Vec<SynUseBinding> {
    let mut bindings = Vec::new();
    for item in items {
        match item {
            syn::Item::Use(item_use) => {
                let is_exported = !matches!(item_use.vis, syn::Visibility::Inherited);
                flatten_syn_use_tree(
                    &item_use.tree,
                    item_use.leading_colon.is_some(),
                    is_exported,
                    &[],
                    &mut bindings,
                );
            }
            syn::Item::ExternCrate(ext) => {
                let crate_name = unraw_ident(&ext.ident);
                let is_exported = !matches!(ext.vis, syn::Visibility::Inherited);
                if let Some((_, alias_ident)) = &ext.rename {
                    let alias = unraw_ident(alias_ident);
                    if alias != "_" {
                        bindings.push(SynUseBinding {
                            leading_colon: true,
                            path: vec![crate_name],
                            local_name: Some(alias),
                            is_exported,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    bindings
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct VerinNs {
    crates: BTreeSet<String>,
    preludes: BTreeSet<String>,
    attrs: BTreeSet<String>,
    mod_edges: BTreeMap<String, BTreeSet<usize>>,
}

impl VerinNs {
    fn with_root_verin() -> Self {
        Self {
            crates: BTreeSet::from(["verin".to_owned()]),
            preludes: BTreeSet::new(),
            attrs: BTreeSet::new(),
            mod_edges: BTreeMap::new(),
        }
    }

    fn insert_all_attrs(&mut self) -> bool {
        let mut changed = false;
        for &macro_name in VERIN_ATTR_MACROS {
            changed |= self.attrs.insert(macro_name.to_owned());
        }
        changed
    }

    fn insert_mod_edge(&mut self, name: &str, target: usize) -> bool {
        self.mod_edges.entry(name.to_owned()).or_default().insert(target)
    }

    fn merge_from(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for item in &other.crates {
            changed |= self.crates.insert(item.clone());
        }
        for item in &other.preludes {
            changed |= self.preludes.insert(item.clone());
        }
        for item in &other.attrs {
            changed |= self.attrs.insert(item.clone());
        }
        for (name, targets) in &other.mod_edges {
            let entry = self.mod_edges.entry(name.clone()).or_default();
            for &target in targets {
                changed |= entry.insert(target);
            }
        }
        changed
    }
}

#[derive(Debug, Clone, Default)]
struct VerinModuleNode {
    parent: Option<usize>,
    bindings: Vec<SynUseBinding>,
    scope: VerinNs,
    exports: VerinNs,
    inline_children: BTreeMap<String, usize>,
}

#[derive(Debug, Clone)]
struct VerinScopeGraph {
    nodes: Vec<VerinModuleNode>,
    macro_forwards: BTreeMap<String, bool>,
}

impl VerinScopeGraph {
    #[cfg(test)]
    fn from_items(items: &[syn::Item]) -> Self {
        let mut graph = Self {
            nodes: vec![VerinModuleNode {
                parent: None,
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            }],
            macro_forwards: BTreeMap::new(),
        };
        let item_refs: Vec<&syn::Item> = items.iter().collect();
        graph.register_module_items(0, &item_refs);
        graph.solve_fixpoint();
        graph
    }

    fn record_macro_rules(&mut self, name: &str, body: TokenStream) {
        let forwards = macro_rules_forwards_verin_attrs(body);
        self.macro_forwards
            .entry(name.to_owned())
            .and_modify(|existing| *existing |= forwards)
            .or_insert(forwards);
    }

    fn record_macro_rules_in_tokens(&mut self, stream: TokenStream) {
        let tokens: Vec<TokenTree> = stream.into_iter().collect();
        let mut idx = 0;
        while idx < tokens.len() {
            match &tokens[idx..] {
                [
                    TokenTree::Ident(kw),
                    TokenTree::Punct(bang),
                    TokenTree::Ident(name),
                    TokenTree::Group(rules_group),
                    ..,
                ] if unraw_ident(kw) == "macro_rules" && bang.as_char() == '!' => {
                    self.record_macro_rules(&unraw_ident(name), rules_group.stream());
                    idx += 4;
                    continue;
                }
                [TokenTree::Group(group), ..] => {
                    self.record_macro_rules_in_tokens(group.stream());
                }
                _ => {}
            }
            idx += 1;
        }
    }

    fn record_item_macro_rules(&mut self, item: &syn::Item) {
        if let syn::Item::Macro(m) = item {
            if is_macro_rules_path(&m.mac.path)
                && let Some(ident) = &m.ident
            {
                self.record_macro_rules(&unraw_ident(ident), m.mac.tokens.clone());
            } else if !is_inert_macro_path(&m.mac.path) {
                self.record_macro_rules_in_tokens(m.mac.tokens.clone());
            }
        }
    }

    fn is_non_forwarding_macro_path(&self, path: &syn::Path) -> bool {
        path.leading_colon.is_none()
            && path.segments.len() == 1
            && self
                .macro_forwards
                .get(&unraw_ident(&path.segments[0].ident))
                .is_some_and(|&forwards| !forwards)
    }

    fn is_non_forwarding_macro_name(&self, name: &str) -> bool {
        self.macro_forwards.get(name).is_some_and(|&forwards| !forwards)
    }

    fn register_module_items(&mut self, mod_id: usize, items: &[&syn::Item]) {
        let bindings = collect_item_use_bindings(items.iter().copied());
        self.nodes[mod_id].bindings.extend(bindings);
        for &item in items {
            self.record_item_macro_rules(item);
            if let syn::Item::Mod(m) = item
                && let Some((_, mod_items)) = &m.content
            {
                let name = unraw_ident(&m.ident);
                let child_id = self.nodes.len();
                self.nodes.push(VerinModuleNode {
                    parent: Some(mod_id),
                    bindings: Vec::new(),
                    scope: VerinNs::with_root_verin(),
                    exports: VerinNs::default(),
                    inline_children: BTreeMap::new(),
                });
                self.nodes[mod_id].inline_children.insert(name.clone(), child_id);
                self.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
                if !matches!(m.vis, syn::Visibility::Inherited) {
                    self.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
                }
                let child_refs: Vec<&syn::Item> = mod_items.iter().collect();
                self.register_module_items(child_id, &child_refs);
            }
        }
    }

    fn fork_with_items(&self, enclosing: usize, items: &[&syn::Item]) -> (Self, usize) {
        let mut forked = self.clone();
        let block_id = forked.nodes.len();
        let parent = forked.nodes[enclosing].parent;
        let scope = forked.nodes[enclosing].scope.clone();
        forked.nodes.push(VerinModuleNode {
            parent,
            bindings: Vec::new(),
            scope,
            exports: VerinNs::default(),
            inline_children: BTreeMap::new(),
        });
        forked.register_module_items(block_id, items);
        forked.solve_fixpoint_from(block_id);
        (forked, block_id)
    }

    fn fork_with_bindings(&self, enclosing: usize, bindings: Vec<SynUseBinding>) -> (Self, usize) {
        let mut forked = self.clone();
        let local_id = forked.nodes.len();
        let parent = forked.nodes[enclosing].parent;
        let scope = forked.nodes[enclosing].scope.clone();
        forked.nodes.push(VerinModuleNode {
            parent,
            bindings,
            scope,
            exports: VerinNs::default(),
            inline_children: BTreeMap::new(),
        });
        forked.solve_fixpoint_from(local_id);
        (forked, local_id)
    }

    fn is_self_or_ancestor(&self, candidate: usize, mut viewer: usize) -> bool {
        loop {
            if candidate == viewer {
                return true;
            }
            let Some(parent) = self.nodes[viewer].parent else {
                return false;
            };
            viewer = parent;
        }
    }

    fn view_ns(&self, viewer: usize, target: usize) -> &VerinNs {
        if self.is_self_or_ancestor(target, viewer) {
            &self.nodes[target].scope
        } else {
            &self.nodes[target].exports
        }
    }

    fn walk_super(&self, mut mod_id: usize, count: usize) -> Option<usize> {
        for _ in 0..count {
            mod_id = self.nodes[mod_id].parent?;
        }
        Some(mod_id)
    }

    fn solve_fixpoint(&mut self) {
        self.solve_fixpoint_from(0);
    }

    fn solve_fixpoint_from(&mut self, start_mod: usize) {
        loop {
            let mut changed = false;
            for mod_id in start_mod..self.nodes.len() {
                let bindings = self.nodes[mod_id].bindings.clone();
                for binding in &bindings {
                    let delta = self.eval_binding(mod_id, binding);
                    if self.nodes[mod_id].scope.merge_from(&delta) {
                        changed = true;
                    }
                    if binding.is_exported && self.nodes[mod_id].exports.merge_from(&delta) {
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn eval_binding(&self, mod_id: usize, binding: &SynUseBinding) -> VerinNs {
        let mut delta = VerinNs::default();
        let segs: Vec<&str> = binding.path.iter().map(String::as_str).collect();
        let local_name = binding.local_name.as_deref();
        if !binding.leading_colon {
            if let ["crate", rest @ ..] = segs.as_slice() {
                self.eval_from_nodes(mod_id, BTreeSet::from([0]), rest, local_name, &mut delta);
                eval_verin_unresolved_suffix_fallback(rest, local_name, &mut delta);
                return delta;
            }
            if let ["self", rest @ ..] = segs.as_slice() {
                self.eval_from_nodes(
                    mod_id,
                    BTreeSet::from([mod_id]),
                    rest,
                    local_name,
                    &mut delta,
                );
                eval_verin_unresolved_suffix_fallback(rest, local_name, &mut delta);
                return delta;
            }
            let super_count = segs.iter().take_while(|&&seg| seg == "super").count();
            if super_count > 0 {
                if let Some(target_id) = self.walk_super(mod_id, super_count) {
                    self.eval_from_nodes(
                        mod_id,
                        BTreeSet::from([target_id]),
                        &segs[super_count..],
                        local_name,
                        &mut delta,
                    );
                }
                eval_verin_unresolved_suffix_fallback(&segs[super_count..], local_name, &mut delta);
                return delta;
            }
            if let [head, rest @ ..] = segs.as_slice()
                && let Some(targets) = self.nodes[mod_id].scope.mod_edges.get(*head)
            {
                self.eval_from_nodes(mod_id, targets.clone(), rest, local_name, &mut delta);
                eval_verin_unresolved_suffix_fallback(rest, local_name, &mut delta);
                return delta;
            }
        }
        eval_direct_verin_binding(
            &self.nodes[mod_id].scope,
            binding.leading_colon,
            &segs,
            local_name,
            &mut delta,
        );
        delta
    }

    fn eval_from_nodes(
        &self,
        viewer: usize,
        mut frontier: BTreeSet<usize>,
        mut rest: &[&str],
        local_name: Option<&str>,
        delta: &mut VerinNs,
    ) {
        loop {
            if frontier.is_empty() {
                return;
            }
            match rest {
                [] => {
                    for &id in &frontier {
                        if let Some(alias) = local_name {
                            delta.insert_mod_edge(alias, id);
                        } else {
                            delta.merge_from(self.view_ns(viewer, id));
                        }
                    }
                    return;
                }
                [name] => {
                    for &id in &frontier {
                        let source = self.view_ns(viewer, id);
                        eval_verin_leaf_in_ns(source, name, local_name, delta);
                        if let Some(targets) = source.mod_edges.get(*name) {
                            for &target in targets {
                                if let Some(alias) = local_name {
                                    delta.insert_mod_edge(alias, target);
                                } else {
                                    delta.merge_from(self.view_ns(viewer, target));
                                }
                            }
                        }
                    }
                    return;
                }
                [head, tail @ ..] => {
                    for &id in &frontier {
                        let source = self.view_ns(viewer, id);
                        eval_verin_multi_in_ns(source, rest, local_name, delta);
                    }
                    let mut next = BTreeSet::new();
                    for &id in &frontier {
                        if let Some(targets) = self.view_ns(viewer, id).mod_edges.get(*head) {
                            next.extend(targets.iter().copied());
                        }
                    }
                    frontier = next;
                    rest = tail;
                }
            }
        }
    }
}

fn eval_verin_leaf_in_ns(
    source: &VerinNs,
    name: &str,
    local_name: Option<&str>,
    delta: &mut VerinNs,
) {
    if source.crates.contains(name) {
        if let Some(alias) = local_name {
            delta.crates.insert(alias.to_owned());
        } else {
            delta.preludes.insert("prelude".to_owned());
            delta.insert_all_attrs();
        }
    }
    if source.preludes.contains(name) {
        if let Some(alias) = local_name {
            delta.preludes.insert(alias.to_owned());
        } else {
            delta.insert_all_attrs();
        }
    }
    if source.attrs.contains(name)
        && let Some(alias) = local_name
    {
        delta.attrs.insert(alias.to_owned());
    }
}

fn eval_verin_multi_in_ns(
    source: &VerinNs,
    rest: &[&str],
    local_name: Option<&str>,
    delta: &mut VerinNs,
) {
    match rest {
        [root, "prelude"] if source.crates.contains(*root) => {
            if let Some(alias) = local_name {
                delta.preludes.insert(alias.to_owned());
            } else {
                delta.insert_all_attrs();
            }
        }
        [root, item] if source.crates.contains(*root) && VERIN_ATTR_MACROS.contains(item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [root, "prelude", item]
            if source.crates.contains(*root) && VERIN_ATTR_MACROS.contains(item) =>
        {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [pre, item] if source.preludes.contains(*pre) && VERIN_ATTR_MACROS.contains(item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        _ => {}
    }
}

fn eval_verin_unresolved_suffix_fallback(
    segs: &[&str],
    local_name: Option<&str>,
    delta: &mut VerinNs,
) {
    match segs {
        [.., "verin"] => {
            if let Some(alias) = local_name {
                delta.crates.insert(alias.to_owned());
            } else {
                delta.preludes.insert("prelude".to_owned());
                delta.insert_all_attrs();
            }
        }
        [.., "verin", "prelude"] => {
            if let Some(alias) = local_name {
                delta.preludes.insert(alias.to_owned());
            } else {
                delta.insert_all_attrs();
            }
        }
        [.., "verin", item] | [.., "verin", "prelude", item]
            if VERIN_ATTR_MACROS.contains(item) =>
        {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        _ => {}
    }
}

fn eval_direct_verin_binding(
    lookup: &VerinNs,
    leading_colon: bool,
    segs: &[&str],
    local_name: Option<&str>,
    delta: &mut VerinNs,
) {
    let is_verin_root = |root: &str| {
        if leading_colon { root == "verin" } else { lookup.crates.contains(root) }
    };
    match segs {
        [root] if is_verin_root(root) => {
            if let Some(alias) = local_name {
                delta.crates.insert(alias.to_owned());
            } else {
                delta.preludes.insert("prelude".to_owned());
                delta.insert_all_attrs();
            }
        }
        [root, "prelude"] if is_verin_root(root) => {
            if let Some(alias) = local_name {
                delta.preludes.insert(alias.to_owned());
            } else {
                delta.insert_all_attrs();
            }
        }
        [root, item] if is_verin_root(root) && VERIN_ATTR_MACROS.contains(item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [root, "prelude", item] if is_verin_root(root) && VERIN_ATTR_MACROS.contains(item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [pre] if !leading_colon && lookup.preludes.contains(*pre) => {
            if let Some(alias) = local_name {
                delta.preludes.insert(alias.to_owned());
            } else {
                delta.insert_all_attrs();
            }
        }
        [pre, item]
            if !leading_colon
                && lookup.preludes.contains(*pre)
                && VERIN_ATTR_MACROS.contains(item) =>
        {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [item] if !leading_colon && lookup.attrs.contains(*item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
struct VerinEnv<'a> {
    graph: &'a VerinScopeGraph,
    mod_id: usize,
}

impl VerinEnv<'_> {
    fn resolve_relative_root<'b>(self, segs: &'b [&'b str]) -> Option<(usize, &'b [&'b str])> {
        if let ["crate", rest @ ..] = segs {
            return Some((0, rest));
        }
        if let ["self", rest @ ..] = segs {
            return Some((self.mod_id, rest));
        }
        let super_count = segs.iter().take_while(|&&seg| seg == "super").count();
        if super_count > 0 {
            let target = self.graph.walk_super(self.mod_id, super_count)?;
            return Some((target, &segs[super_count..]));
        }
        Some((self.mod_id, segs))
    }
}

fn scope_matches_verin_path(scope: &VerinNs, has_leading: bool, seg_refs: &[&str]) -> bool {
    let is_verin_root = |root: &str| {
        if has_leading { root == "verin" } else { scope.crates.contains(root) }
    };
    match seg_refs {
        [root, item] if VERIN_ATTR_MACROS.contains(item) => {
            is_verin_root(root) || (!has_leading && scope.preludes.contains(*root))
        }
        [root, "prelude", item] if VERIN_ATTR_MACROS.contains(item) => is_verin_root(root),
        [item] if !has_leading => scope.attrs.contains(*item),
        _ => false,
    }
}

fn meta_uses_verin(meta: &syn::Meta, env: VerinEnv<'_>) -> bool {
    let path = meta.path();
    let has_leading = path.leading_colon.is_some();
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();

    if scope_matches_verin_path(&env.graph.nodes[env.mod_id].scope, has_leading, &seg_refs) {
        return true;
    }

    if !has_leading
        && matches!(seg_refs.first(), Some(&"crate" | &"super"))
        && matches!(
            seg_refs.as_slice(),
            [.., "verin", item] | [.., "verin", "prelude", item] if VERIN_ATTR_MACROS.contains(item)
        )
    {
        return true;
    }

    if !has_leading && let Some((base_id, rel_segs)) = env.resolve_relative_root(&seg_refs) {
        let mut frontier = BTreeSet::from([base_id]);
        for split in 0..rel_segs.len() {
            if frontier.iter().any(|&id| {
                scope_matches_verin_path(
                    env.graph.view_ns(env.mod_id, id),
                    false,
                    &rel_segs[split..],
                )
            }) {
                return true;
            }
            let mut next = BTreeSet::new();
            for &id in &frontier {
                if let Some(targets) =
                    env.graph.view_ns(env.mod_id, id).mod_edges.get(rel_segs[split])
                {
                    next.extend(targets.iter().copied());
                }
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
    }

    let is_cfg_attr = matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"]);
    if is_cfg_attr && let syn::Meta::List(list) = meta {
        let mut iter = list.tokens.clone().into_iter();
        for tt in &mut iter {
            if matches!(tt, TokenTree::Punct(ref p) if p.as_char() == ',') {
                break;
            }
        }
        let rest: TokenStream = iter.collect();
        let parser = syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated;
        if let Ok(nested) = syn::parse::Parser::parse2(parser, rest) {
            return nested.iter().any(|item| meta_uses_verin(item, env));
        }
    }
    false
}

fn attrs_use_verin(attrs: &[syn::Attribute], env: VerinEnv<'_>) -> bool {
    attrs.iter().any(|attr| meta_uses_verin(&attr.meta, env))
}

fn items_use_verin(items: &[syn::Item], env: VerinEnv<'_>) -> bool {
    for item in items {
        if item_uses_verin(item, env) {
            return true;
        }
    }
    false
}

fn is_inert_macro_path(path: &syn::Path) -> bool {
    path.segments
        .last()
        .is_some_and(|seg| matches!(unraw_ident(&seg.ident).as_str(), "stringify" | "concat"))
}

fn is_macro_rules_path(path: &syn::Path) -> bool {
    path.is_ident("macro_rules")
}

fn extract_macro_rules_arms(stream: TokenStream) -> Vec<(TokenStream, TokenStream)> {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut arms = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [
                TokenTree::Group(matcher),
                TokenTree::Punct(eq),
                TokenTree::Punct(gt),
                TokenTree::Group(transcriber),
                ..,
            ] if eq.as_char() == '=' && gt.as_char() == '>' => {
                arms.push((matcher.stream(), transcriber.stream()));
                i += 4;
                if matches!(tokens.get(i), Some(TokenTree::Punct(semi)) if semi.as_char() == ';') {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    arms
}

fn extract_macro_rules_expansion_bodies(stream: TokenStream) -> Vec<TokenStream> {
    extract_macro_rules_arms(stream).into_iter().map(|(_, body)| body).collect()
}

fn collect_matcher_metavars(
    stream: TokenStream,
    bindings: &mut BTreeMap<String, BTreeSet<String>>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [
                TokenTree::Punct(dollar),
                TokenTree::Ident(var),
                TokenTree::Punct(colon),
                TokenTree::Ident(kind),
                ..,
            ] if dollar.as_char() == '$' && colon.as_char() == ':' => {
                bindings.entry(unraw_ident(var)).or_default().insert(unraw_ident(kind));
                i += 4;
                continue;
            }
            [TokenTree::Group(group), ..] => {
                collect_matcher_metavars(group.stream(), bindings);
            }
            _ => {}
        }
        i += 1;
    }
}

fn body_forwards_verin_metavar(
    stream: TokenStream,
    in_attr: bool,
    bindings: &BTreeMap<String, BTreeSet<String>>,
) -> bool {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                if body_forwards_verin_metavar(group.stream(), true, bindings) {
                    return true;
                }
                i += 2;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(group), ..]
                if p.as_char() == '#'
                    && bang.as_char() == '!'
                    && group.delimiter() == Delimiter::Bracket =>
            {
                if body_forwards_verin_metavar(group.stream(), true, bindings) {
                    return true;
                }
                i += 3;
                continue;
            }
            [TokenTree::Punct(dollar), TokenTree::Ident(var), ..] if dollar.as_char() == '$' => {
                let var_name = unraw_ident(var);
                if let Some(kinds) = bindings.get(&var_name)
                    && (in_attr
                        || kinds.iter().any(|k| {
                            matches!(
                                k.as_str(),
                                "tt" | "item" | "meta" | "stmt" | "block" | "expr" | "expr_2021"
                            )
                        }))
                {
                    return true;
                }
                i += 2;
                continue;
            }
            [TokenTree::Group(group), ..]
                if body_forwards_verin_metavar(group.stream(), in_attr, bindings) =>
            {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn macro_rules_forwards_verin_attrs(stream: TokenStream) -> bool {
    extract_macro_rules_arms(stream).into_iter().any(|(matcher, body)| {
        let mut bindings = BTreeMap::new();
        collect_matcher_metavars(matcher, &mut bindings);
        body_forwards_verin_metavar(body, false, &bindings)
    })
}

fn collect_token_use_bindings(tokens: &[TokenTree]) -> Vec<SynUseBinding> {
    let mut bindings = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Ident(id) if id == "use" => {
                if let Some(semi_rel) = tokens[i + 1..]
                    .iter()
                    .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 1 + semi_rel;
                    let stmt_stream: TokenStream = tokens[i..=end].iter().cloned().collect();
                    let normalized = rewrite_dollar_crate_tokens(stmt_stream);
                    if let Ok(item_use) = syn::parse2::<syn::ItemUse>(normalized) {
                        let is_exported = !matches!(item_use.vis, syn::Visibility::Inherited);
                        flatten_syn_use_tree(
                            &item_use.tree,
                            item_use.leading_colon.is_some(),
                            is_exported,
                            &[],
                            &mut bindings,
                        );
                    }
                    i = end + 1;
                    continue;
                }
            }
            TokenTree::Ident(id) if id == "extern" => {
                if let Some(TokenTree::Ident(next)) = tokens.get(i + 1)
                    && next == "crate"
                    && let Some(semi_rel) = tokens[i + 2..]
                        .iter()
                        .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 2 + semi_rel;
                    let stmt_stream: TokenStream = tokens[i..=end].iter().cloned().collect();
                    if let Ok(ext) = syn::parse2::<syn::ItemExternCrate>(stmt_stream)
                        && let Some((_, alias_ident)) = &ext.rename
                    {
                        let alias = unraw_ident(alias_ident);
                        if alias != "_" {
                            bindings.push(SynUseBinding {
                                leading_colon: true,
                                path: vec![unraw_ident(&ext.ident)],
                                local_name: Some(alias),
                                is_exported: !matches!(ext.vis, syn::Visibility::Inherited),
                            });
                        }
                    }
                    i = end + 1;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bindings
}

fn rewrite_dollar_crate_tokens(stream: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [TokenTree::Punct(dollar), TokenTree::Ident(kw), ..]
                if dollar.as_char() == '$' && unraw_ident(kw) == "crate" =>
            {
                out.push(TokenTree::Ident(kw.clone()));
                i += 2;
                continue;
            }
            [TokenTree::Group(group), ..] => {
                let mut rebuilt = proc_macro2::Group::new(
                    group.delimiter(),
                    rewrite_dollar_crate_tokens(group.stream()),
                );
                rebuilt.set_span(group.span());
                out.push(TokenTree::Group(rebuilt));
            }
            [tok, ..] => out.push(tok.clone()),
            [] => break,
        }
        i += 1;
    }
    out.into_iter().collect()
}

fn attr_tokens_use_verin(stream: TokenStream, env: VerinEnv<'_>) -> bool {
    let normalized = rewrite_dollar_crate_tokens(stream);
    syn::parse2::<syn::Meta>(normalized).is_ok_and(|meta| meta_uses_verin(&meta, env))
}

fn tokens_use_verin(stream: TokenStream, enclosing: VerinEnv<'_>) -> bool {
    if let Ok(parsed) = syn::parse2::<syn::File>(stream.clone()) {
        let item_refs: Vec<&syn::Item> = parsed.items.iter().collect();
        let (forked, local_id) = enclosing.graph.fork_with_items(enclosing.mod_id, &item_refs);
        let env = VerinEnv { graph: &forked, mod_id: local_id };
        return attrs_use_verin(&parsed.attrs, env) || items_use_verin(&parsed.items, env);
    }

    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let local_bindings = collect_token_use_bindings(&tokens);
    let forked_storage;
    let env = if local_bindings.is_empty() {
        enclosing
    } else {
        let (forked, local_id) =
            enclosing.graph.fork_with_bindings(enclosing.mod_id, local_bindings);
        forked_storage = forked;
        VerinEnv { graph: &forked_storage, mod_id: local_id }
    };

    let mut idx = 0;
    while idx < tokens.len() {
        match &tokens[idx..] {
            [
                TokenTree::Ident(kw),
                TokenTree::Punct(bang),
                TokenTree::Ident(_name),
                TokenTree::Group(rules_group),
                ..,
            ] if unraw_ident(kw) == "macro_rules" && bang.as_char() == '!' => {
                if extract_macro_rules_expansion_bodies(rules_group.stream())
                    .into_iter()
                    .any(|body| tokens_use_verin(body, env))
                {
                    return true;
                }
                idx += 4;
                continue;
            }
            [TokenTree::Ident(id), TokenTree::Punct(bang), TokenTree::Group(_), ..]
                if bang.as_char() == '!'
                    && (matches!(unraw_ident(id).as_str(), "stringify" | "concat")
                        || ((idx < 2
                            || !matches!(
                                &tokens[idx - 2..idx],
                                [TokenTree::Punct(p1), TokenTree::Punct(p2)]
                                    if p1.as_char() == ':' && p2.as_char() == ':'
                            ))
                            && env.graph.is_non_forwarding_macro_name(&unraw_ident(id)))) =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                if attr_tokens_use_verin(group.stream(), env) {
                    return true;
                }
                idx += 2;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(group), ..]
                if p.as_char() == '#'
                    && bang.as_char() == '!'
                    && group.delimiter() == Delimiter::Bracket =>
            {
                if attr_tokens_use_verin(group.stream(), env) {
                    return true;
                }
                idx += 3;
                continue;
            }
            [TokenTree::Group(group), ..] if tokens_use_verin(group.stream(), env) => {
                return true;
            }
            _ => {}
        }
        idx += 1;
    }
    false
}

fn macro_uses_verin(mac: &syn::Macro, enclosing: VerinEnv<'_>) -> bool {
    if is_inert_macro_path(&mac.path) {
        return false;
    }
    if is_macro_rules_path(&mac.path) {
        return extract_macro_rules_expansion_bodies(mac.tokens.clone())
            .into_iter()
            .any(|body| tokens_use_verin(body, enclosing));
    }
    if enclosing.graph.is_non_forwarding_macro_path(&mac.path) {
        return false;
    }
    tokens_use_verin(mac.tokens.clone(), enclosing)
}

struct VerinExprVisitor<'a> {
    env: VerinEnv<'a>,
    found: bool,
}

impl<'ast> syn::visit::Visit<'ast> for VerinExprVisitor<'_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.found {
            return;
        }
        if block_uses_verin(block, self.env) {
            self.found = true;
        }
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.found {
            return;
        }
        if item_uses_verin(item, self.env) {
            self.found = true;
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.found {
            return;
        }
        if macro_uses_verin(mac, self.env) {
            self.found = true;
        }
    }
}

fn expr_uses_verin(expr: &syn::Expr, env: VerinEnv<'_>) -> bool {
    let mut visitor = VerinExprVisitor { env, found: false };
    syn::visit::visit_expr(&mut visitor, expr);
    visitor.found
}

fn items_affect_local_scope(items: &[&syn::Item]) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            syn::Item::Use(_) | syn::Item::ExternCrate(_) | syn::Item::Mod(_) | syn::Item::Macro(_)
        )
    })
}

fn block_uses_verin(block: &syn::Block, enclosing: VerinEnv<'_>) -> bool {
    let local_items: Vec<&syn::Item> = block
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            syn::Stmt::Item(item) => Some(item),
            _ => None,
        })
        .collect();
    let forked_storage;
    let env = if items_affect_local_scope(&local_items) {
        let (forked, block_id) = enclosing.graph.fork_with_items(enclosing.mod_id, &local_items);
        forked_storage = forked;
        VerinEnv { graph: &forked_storage, mod_id: block_id }
    } else {
        enclosing
    };
    for stmt in &block.stmts {
        match stmt {
            syn::Stmt::Item(item) if item_uses_verin(item, env) => return true,
            syn::Stmt::Local(local) => {
                if attrs_use_verin(&local.attrs, env)
                    || local.init.as_ref().is_some_and(|init| {
                        expr_uses_verin(&init.expr, env)
                            || init
                                .diverge
                                .as_ref()
                                .is_some_and(|(_, expr)| expr_uses_verin(expr, env))
                    })
                {
                    return true;
                }
            }
            syn::Stmt::Expr(expr, _) if expr_uses_verin(expr, env) => return true,
            syn::Stmt::Macro(stmt_mac)
                if attrs_use_verin(&stmt_mac.attrs, env)
                    || macro_uses_verin(&stmt_mac.mac, env) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn item_uses_verin(item: &syn::Item, env: VerinEnv<'_>) -> bool {
    match item {
        syn::Item::Struct(s) => attrs_use_verin(&s.attrs, env),
        syn::Item::Enum(e) => attrs_use_verin(&e.attrs, env),
        syn::Item::Union(u) => attrs_use_verin(&u.attrs, env),
        syn::Item::Type(t) => attrs_use_verin(&t.attrs, env),
        syn::Item::Const(c) => attrs_use_verin(&c.attrs, env) || expr_uses_verin(&c.expr, env),
        syn::Item::Static(s) => attrs_use_verin(&s.attrs, env) || expr_uses_verin(&s.expr, env),
        syn::Item::Fn(f) => attrs_use_verin(&f.attrs, env) || block_uses_verin(&f.block, env),
        syn::Item::Macro(m) => attrs_use_verin(&m.attrs, env) || macro_uses_verin(&m.mac, env),
        syn::Item::Mod(m) => {
            if attrs_use_verin(&m.attrs, env) {
                return true;
            }
            if let Some((_, mod_items)) = &m.content {
                let name = unraw_ident(&m.ident);
                if let Some(&child_id) = env.graph.nodes[env.mod_id].inline_children.get(&name) {
                    let child_env = VerinEnv { graph: env.graph, mod_id: child_id };
                    return items_use_verin(mod_items, child_env);
                }
            }
            false
        }
        syn::Item::Impl(imp) => {
            attrs_use_verin(&imp.attrs, env)
                || imp.items.iter().any(|impl_item| match impl_item {
                    syn::ImplItem::Fn(f) => {
                        attrs_use_verin(&f.attrs, env) || block_uses_verin(&f.block, env)
                    }
                    syn::ImplItem::Const(c) => {
                        attrs_use_verin(&c.attrs, env) || expr_uses_verin(&c.expr, env)
                    }
                    syn::ImplItem::Type(t) => attrs_use_verin(&t.attrs, env),
                    syn::ImplItem::Macro(m) => {
                        attrs_use_verin(&m.attrs, env) || macro_uses_verin(&m.mac, env)
                    }
                    _ => false,
                })
        }
        syn::Item::Trait(tr) => {
            attrs_use_verin(&tr.attrs, env)
                || tr.items.iter().any(|trait_item| match trait_item {
                    syn::TraitItem::Fn(f) => {
                        attrs_use_verin(&f.attrs, env)
                            || f.default.as_ref().is_some_and(|b| block_uses_verin(b, env))
                    }
                    syn::TraitItem::Const(c) => {
                        attrs_use_verin(&c.attrs, env)
                            || c.default.as_ref().is_some_and(|(_, e)| expr_uses_verin(e, env))
                    }
                    syn::TraitItem::Type(t) => attrs_use_verin(&t.attrs, env),
                    syn::TraitItem::Macro(m) => {
                        attrs_use_verin(&m.attrs, env) || macro_uses_verin(&m.mac, env)
                    }
                    _ => false,
                })
        }
        _ => false,
    }
}

fn extract_mod_path_attr(attrs: &[syn::Attribute]) -> Option<String> {
    for attr in attrs {
        let segs: Vec<String> =
            attr.meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if segs.len() == 1
            && segs[0] == "path"
            && let syn::Meta::NameValue(nv) = &attr.meta
            && let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(lit), .. }) = &nv.value
        {
            return Some(lit.value());
        }
    }
    None
}

fn module_search_dirs(file: &Path, is_root_or_path_attr: bool) -> (PathBuf, PathBuf) {
    let parent = file.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let file_name = file.file_name().and_then(|name| name.to_str()).unwrap_or("");
    let parent_name = parent.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if is_root_or_path_attr
        || matches!(file_name, "lib.rs" | "main.rs" | "mod.rs" | "build.rs")
        || matches!(parent_name, "tests" | "benches" | "examples" | "bin")
    {
        return (parent.clone(), parent);
    }
    if let Some(stem) = file.file_stem().and_then(|stem| stem.to_str())
        && !stem.is_empty()
    {
        return (parent.clone(), parent.join(stem));
    }
    (parent.clone(), parent)
}

fn module_search_dirs_for_known_root(
    file: &Path,
    is_root_or_path_attr: bool,
) -> (PathBuf, PathBuf) {
    let parent = file.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let file_name = file.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if is_root_or_path_attr || file_name == "mod.rs" {
        return (parent.clone(), parent);
    }
    if let Some(stem) = file.file_stem().and_then(|stem| stem.to_str())
        && !stem.is_empty()
    {
        return (parent.clone(), parent.join(stem));
    }
    (parent.clone(), parent)
}

fn resolve_out_of_line_mod_file(
    item_mod: &syn::ItemMod,
    path_attr_dir: &Path,
    submod_dir: &Path,
) -> Option<(PathBuf, bool)> {
    if let Some(rel) = extract_mod_path_attr(&item_mod.attrs) {
        let candidate = path_attr_dir.join(rel);
        return candidate.is_file().then_some((candidate, true));
    }
    let name = unraw_ident(&item_mod.ident);
    let direct = submod_dir.join(format!("{name}.rs"));
    if direct.is_file() {
        return Some((direct, false));
    }
    let nested = submod_dir.join(&name).join("mod.rs");
    if nested.is_file() {
        return Some((nested, false));
    }
    None
}

fn load_verin_module_files(
    graph: &mut VerinScopeGraph,
    mod_id: usize,
    items: &[syn::Item],
    path_attr_dir: &Path,
    submod_dir: &Path,
    visited_files: &mut BTreeSet<PathBuf>,
    loaded: &mut Vec<(usize, syn::File)>,
) -> Result<(), String> {
    let bindings = collect_item_use_bindings(items.iter());
    graph.nodes[mod_id].bindings.extend(bindings);
    for item in items {
        graph.record_item_macro_rules(item);
        let syn::Item::Mod(m) = item else {
            continue;
        };
        let name = unraw_ident(&m.ident);
        if let Some((_, mod_items)) = &m.content {
            let child_id = graph.nodes.len();
            graph.nodes.push(VerinModuleNode {
                parent: Some(mod_id),
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            });
            graph.nodes[mod_id].inline_children.insert(name.clone(), child_id);
            graph.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
            if !matches!(m.vis, syn::Visibility::Inherited) {
                graph.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
            }
            let inner_dir = extract_mod_path_attr(&m.attrs)
                .map_or_else(|| submod_dir.join(&name), |rel| path_attr_dir.join(rel));
            load_verin_module_files(
                graph,
                child_id,
                mod_items,
                &inner_dir,
                &inner_dir,
                visited_files,
                loaded,
            )?;
        } else if let Some((mod_file, is_path_attr)) =
            resolve_out_of_line_mod_file(m, path_attr_dir, submod_dir)
        {
            let canonical = fs::canonicalize(&mod_file).unwrap_or_else(|_| mod_file.clone());
            if !visited_files.insert(canonical) {
                continue;
            }
            let content = fs::read_to_string(&mod_file)
                .map_err(|err| format!("failed to read `{}`: {err}", mod_file.display()))?;
            let parsed = syn::parse_file(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", mod_file.display()))?;
            let child_id = graph.nodes.len();
            graph.nodes.push(VerinModuleNode {
                parent: Some(mod_id),
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            });
            graph.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
            if !matches!(m.vis, syn::Visibility::Inherited) {
                graph.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
            }
            let (child_path_dir, child_submod_dir) = module_search_dirs(&mod_file, is_path_attr);
            load_verin_module_files(
                graph,
                child_id,
                &parsed.items,
                &child_path_dir,
                &child_submod_dir,
                visited_files,
                loaded,
            )?;
            loaded.push((child_id, parsed));
        }
    }
    Ok(())
}

fn crate_src_uses_verin_macros(src_dir: &Path) -> Result<bool, String> {
    let mut rs_files = Vec::new();
    collect_files(src_dir, &mut rs_files)?;
    rs_files.sort();
    let rs_files: Vec<PathBuf> = rs_files
        .into_iter()
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("rs"))
        .collect();

    let mut visited_files = BTreeSet::new();
    let mut ordered_roots = Vec::new();
    for root_name in ["lib.rs", "main.rs"] {
        let candidate = src_dir.join(root_name);
        if candidate.is_file() {
            ordered_roots.push(candidate);
        }
    }
    for file in rs_files {
        if !ordered_roots.contains(&file) {
            ordered_roots.push(file);
        }
    }

    for entry_file in ordered_roots {
        let canonical = fs::canonicalize(&entry_file).unwrap_or_else(|_| entry_file.clone());
        if !visited_files.insert(canonical) {
            continue;
        }
        let content = fs::read_to_string(&entry_file)
            .map_err(|err| format!("failed to read `{}`: {err}", entry_file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", entry_file.display()))?;
        let mut graph = VerinScopeGraph {
            nodes: vec![VerinModuleNode {
                parent: None,
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            }],
            macro_forwards: BTreeMap::new(),
        };
        let (path_dir, submod_dir) = module_search_dirs(&entry_file, false);
        let mut loaded = Vec::new();
        load_verin_module_files(
            &mut graph,
            0,
            &parsed.items,
            &path_dir,
            &submod_dir,
            &mut visited_files,
            &mut loaded,
        )?;
        graph.solve_fixpoint();
        let root_env = VerinEnv { graph: &graph, mod_id: 0 };
        if attrs_use_verin(&parsed.attrs, root_env) || items_use_verin(&parsed.items, root_env) {
            return Ok(true);
        }
        for (child_id, child_file) in &loaded {
            let child_env = VerinEnv { graph: &graph, mod_id: *child_id };
            if attrs_use_verin(&child_file.attrs, child_env)
                || items_use_verin(&child_file.items, child_env)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
fn source_uses_verin_macros(source: &str) -> Result<bool, String> {
    let parsed = syn::parse_file(source).map_err(|err| err.to_string())?;
    let graph = VerinScopeGraph::from_items(&parsed.items);
    let root_env = VerinEnv { graph: &graph, mod_id: 0 };
    Ok(attrs_use_verin(&parsed.attrs, root_env) || items_use_verin(&parsed.items, root_env))
}

/// Enforce that every manual generic `impl<...> ... JsonSchema for ...` in
/// `crates/` and `apps/` overrides `fn schema_id()` unconditionally so
/// distinct type parameterizations never collide on a shared constant `$defs`
/// identity.
pub(crate) fn check_generic_json_schema_id(repo_root: &Path) -> Result<(), String> {
    for root in ["crates", "apps"] {
        let root_dir = repo_root.join(root);
        let mut files = Vec::new();
        collect_files(&root_dir, &mut files)?;
        files.sort();
        let rs_files: Vec<PathBuf> = files
            .into_iter()
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("rs"))
            .collect();

        let mut ordered = Vec::new();
        for file in &rs_files {
            if matches!(file.file_name().and_then(|n| n.to_str()), Some("lib.rs" | "main.rs")) {
                ordered.push(file.clone());
            }
        }
        for file in rs_files {
            if !ordered.contains(&file) {
                ordered.push(file);
            }
        }

        let mut visited_files = BTreeSet::new();
        for entry_file in ordered {
            let canonical = fs::canonicalize(&entry_file).unwrap_or_else(|_| entry_file.clone());
            if !visited_files.insert(canonical) {
                continue;
            }
            let content = fs::read_to_string(&entry_file)
                .map_err(|err| format!("failed to read `{}`: {err}", entry_file.display()))?;
            let parsed = syn::parse_file(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", entry_file.display()))?;
            let mut graph = JsonSchemaScopeGraph {
                nodes: vec![JsonSchemaModuleNode {
                    parent: None,
                    bindings: Vec::new(),
                    scope: JsonSchemaNs::with_root_schemars(),
                    exports: JsonSchemaNs::default(),
                    inline_children: BTreeMap::new(),
                }],
                macro_forwards: BTreeMap::new(),
            };
            let (path_dir, submod_dir) = module_search_dirs(&entry_file, false);
            let mut loaded = Vec::new();
            load_json_schema_module_files(
                &mut graph,
                0,
                &parsed.items,
                &path_dir,
                &submod_dir,
                &mut visited_files,
                &mut loaded,
            )?;
            graph.solve_fixpoint();
            let root_env = JsonSchemaEnv { graph: &graph, mod_id: 0 };
            if let Some(line) = find_missing_schema_id_in_items(&parsed.items, root_env) {
                return Err(format!(
                    "generic `JsonSchema` impl missing unconditional `fn schema_id` in `{}:{line}`",
                    entry_file.display(),
                ));
            }
            for (child_id, child_path, child_file) in &loaded {
                let child_env = JsonSchemaEnv { graph: &graph, mod_id: *child_id };
                if let Some(line) = find_missing_schema_id_in_items(&child_file.items, child_env) {
                    return Err(format!(
                        "generic `JsonSchema` impl missing unconditional `fn schema_id` in `{}:{line}`",
                        child_path.display(),
                    ));
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct JsonSchemaNs {
    crates: BTreeSet<String>,
    traits: BTreeSet<String>,
    mod_edges: BTreeMap<String, BTreeSet<usize>>,
}

impl JsonSchemaNs {
    fn with_root_schemars() -> Self {
        Self {
            crates: BTreeSet::from(["schemars".to_owned()]),
            traits: BTreeSet::from(["JsonSchema".to_owned()]),
            mod_edges: BTreeMap::new(),
        }
    }

    fn insert_mod_edge(&mut self, name: &str, target: usize) -> bool {
        self.mod_edges.entry(name.to_owned()).or_default().insert(target)
    }

    fn merge_from(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for item in &other.crates {
            changed |= self.crates.insert(item.clone());
        }
        for item in &other.traits {
            changed |= self.traits.insert(item.clone());
        }
        for (name, targets) in &other.mod_edges {
            let entry = self.mod_edges.entry(name.clone()).or_default();
            for &target in targets {
                changed |= entry.insert(target);
            }
        }
        changed
    }
}

#[derive(Debug, Clone, Default)]
struct JsonSchemaModuleNode {
    parent: Option<usize>,
    bindings: Vec<SynUseBinding>,
    scope: JsonSchemaNs,
    exports: JsonSchemaNs,
    inline_children: BTreeMap<String, usize>,
}

#[derive(Debug, Clone)]
struct JsonSchemaScopeGraph {
    nodes: Vec<JsonSchemaModuleNode>,
    macro_forwards: BTreeMap<String, bool>,
}

impl JsonSchemaScopeGraph {
    #[cfg(test)]
    fn from_items(items: &[syn::Item]) -> Self {
        let mut graph = Self {
            nodes: vec![JsonSchemaModuleNode {
                parent: None,
                bindings: Vec::new(),
                scope: JsonSchemaNs::with_root_schemars(),
                exports: JsonSchemaNs::default(),
                inline_children: BTreeMap::new(),
            }],
            macro_forwards: BTreeMap::new(),
        };
        let item_refs: Vec<&syn::Item> = items.iter().collect();
        graph.register_module_items(0, &item_refs);
        graph.solve_fixpoint();
        graph
    }

    fn record_macro_rules(&mut self, name: &str, body: TokenStream) {
        let forwards = macro_rules_forwards_json_schema_impl(body);
        self.macro_forwards
            .entry(name.to_owned())
            .and_modify(|existing| *existing |= forwards)
            .or_insert(forwards);
    }

    fn record_macro_rules_in_tokens(&mut self, stream: TokenStream) {
        let tokens: Vec<TokenTree> = stream.into_iter().collect();
        let mut idx = 0;
        while idx < tokens.len() {
            match &tokens[idx..] {
                [
                    TokenTree::Ident(kw),
                    TokenTree::Punct(bang),
                    TokenTree::Ident(name),
                    TokenTree::Group(rules_group),
                    ..,
                ] if unraw_ident(kw) == "macro_rules" && bang.as_char() == '!' => {
                    self.record_macro_rules(&unraw_ident(name), rules_group.stream());
                    idx += 4;
                    continue;
                }
                [TokenTree::Group(group), ..] => {
                    self.record_macro_rules_in_tokens(group.stream());
                }
                _ => {}
            }
            idx += 1;
        }
    }

    fn record_item_macro_rules(&mut self, item: &syn::Item) {
        if let syn::Item::Macro(m) = item {
            if is_macro_rules_path(&m.mac.path)
                && let Some(ident) = &m.ident
            {
                self.record_macro_rules(&unraw_ident(ident), m.mac.tokens.clone());
            } else if !is_inert_macro_path(&m.mac.path) {
                self.record_macro_rules_in_tokens(m.mac.tokens.clone());
            }
        }
    }

    fn is_non_forwarding_macro_path(&self, path: &syn::Path) -> bool {
        path.leading_colon.is_none()
            && path.segments.len() == 1
            && self
                .macro_forwards
                .get(&unraw_ident(&path.segments[0].ident))
                .is_some_and(|&forwards| !forwards)
    }

    fn is_non_forwarding_macro_name(&self, name: &str) -> bool {
        self.macro_forwards.get(name).is_some_and(|&forwards| !forwards)
    }

    fn register_module_items(&mut self, mod_id: usize, items: &[&syn::Item]) {
        let bindings = collect_item_use_bindings(items.iter().copied());
        self.nodes[mod_id].bindings.extend(bindings);
        for &item in items {
            self.record_item_macro_rules(item);
            if let syn::Item::Mod(m) = item
                && let Some((_, mod_items)) = &m.content
            {
                let name = unraw_ident(&m.ident);
                let child_id = self.nodes.len();
                self.nodes.push(JsonSchemaModuleNode {
                    parent: Some(mod_id),
                    bindings: Vec::new(),
                    scope: JsonSchemaNs::with_root_schemars(),
                    exports: JsonSchemaNs::default(),
                    inline_children: BTreeMap::new(),
                });
                self.nodes[mod_id].inline_children.insert(name.clone(), child_id);
                self.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
                if !matches!(m.vis, syn::Visibility::Inherited) {
                    self.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
                }
                let child_refs: Vec<&syn::Item> = mod_items.iter().collect();
                self.register_module_items(child_id, &child_refs);
            }
        }
    }

    fn fork_with_items(&self, enclosing: usize, items: &[&syn::Item]) -> (Self, usize) {
        let mut forked = self.clone();
        let block_id = forked.nodes.len();
        let parent = forked.nodes[enclosing].parent;
        let scope = forked.nodes[enclosing].scope.clone();
        forked.nodes.push(JsonSchemaModuleNode {
            parent,
            bindings: Vec::new(),
            scope,
            exports: JsonSchemaNs::default(),
            inline_children: BTreeMap::new(),
        });
        forked.register_module_items(block_id, items);
        forked.solve_fixpoint_from(block_id);
        (forked, block_id)
    }

    fn fork_with_bindings(&self, enclosing: usize, bindings: Vec<SynUseBinding>) -> (Self, usize) {
        let mut forked = self.clone();
        let local_id = forked.nodes.len();
        let parent = forked.nodes[enclosing].parent;
        let scope = forked.nodes[enclosing].scope.clone();
        forked.nodes.push(JsonSchemaModuleNode {
            parent,
            bindings,
            scope,
            exports: JsonSchemaNs::default(),
            inline_children: BTreeMap::new(),
        });
        forked.solve_fixpoint_from(local_id);
        (forked, local_id)
    }

    fn is_self_or_ancestor(&self, candidate: usize, mut viewer: usize) -> bool {
        loop {
            if candidate == viewer {
                return true;
            }
            let Some(parent) = self.nodes[viewer].parent else {
                return false;
            };
            viewer = parent;
        }
    }

    fn view_ns(&self, viewer: usize, target: usize) -> &JsonSchemaNs {
        if self.is_self_or_ancestor(target, viewer) {
            &self.nodes[target].scope
        } else {
            &self.nodes[target].exports
        }
    }

    fn walk_super(&self, mut mod_id: usize, count: usize) -> Option<usize> {
        for _ in 0..count {
            mod_id = self.nodes[mod_id].parent?;
        }
        Some(mod_id)
    }

    fn solve_fixpoint(&mut self) {
        self.solve_fixpoint_from(0);
    }

    fn solve_fixpoint_from(&mut self, start_mod: usize) {
        loop {
            let mut changed = false;
            for mod_id in start_mod..self.nodes.len() {
                let bindings = self.nodes[mod_id].bindings.clone();
                for binding in &bindings {
                    let delta = self.eval_binding(mod_id, binding);
                    if self.nodes[mod_id].scope.merge_from(&delta) {
                        changed = true;
                    }
                    if binding.is_exported && self.nodes[mod_id].exports.merge_from(&delta) {
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn eval_binding(&self, mod_id: usize, binding: &SynUseBinding) -> JsonSchemaNs {
        let mut delta = JsonSchemaNs::default();
        let segs: Vec<&str> = binding.path.iter().map(String::as_str).collect();
        let local_name = binding.local_name.as_deref();
        if !binding.leading_colon {
            if let ["crate", rest @ ..] = segs.as_slice() {
                self.eval_from_nodes(mod_id, BTreeSet::from([0]), rest, local_name, &mut delta);
                if matches!(rest, [.., "JsonSchema"])
                    && let Some(alias) = local_name
                {
                    delta.traits.insert(alias.to_owned());
                }
                return delta;
            }
            if let ["self", rest @ ..] = segs.as_slice() {
                self.eval_from_nodes(
                    mod_id,
                    BTreeSet::from([mod_id]),
                    rest,
                    local_name,
                    &mut delta,
                );
                if matches!(rest, [.., "JsonSchema"])
                    && let Some(alias) = local_name
                {
                    delta.traits.insert(alias.to_owned());
                }
                return delta;
            }
            let super_count = segs.iter().take_while(|&&seg| seg == "super").count();
            if super_count > 0 {
                if let Some(target_id) = self.walk_super(mod_id, super_count) {
                    self.eval_from_nodes(
                        mod_id,
                        BTreeSet::from([target_id]),
                        &segs[super_count..],
                        local_name,
                        &mut delta,
                    );
                }
                if matches!(&segs[super_count..], [.., "JsonSchema"])
                    && let Some(alias) = local_name
                {
                    delta.traits.insert(alias.to_owned());
                }
                return delta;
            }
            if let [head, rest @ ..] = segs.as_slice()
                && let Some(targets) = self.nodes[mod_id].scope.mod_edges.get(*head)
            {
                self.eval_from_nodes(mod_id, targets.clone(), rest, local_name, &mut delta);
                if matches!(rest, [.., "JsonSchema"])
                    && let Some(alias) = local_name
                {
                    delta.traits.insert(alias.to_owned());
                }
                return delta;
            }
        }
        eval_direct_json_schema_binding(
            &self.nodes[mod_id].scope,
            binding.leading_colon,
            &segs,
            local_name,
            &mut delta,
        );
        delta
    }

    fn eval_from_nodes(
        &self,
        viewer: usize,
        mut frontier: BTreeSet<usize>,
        mut rest: &[&str],
        local_name: Option<&str>,
        delta: &mut JsonSchemaNs,
    ) {
        loop {
            if frontier.is_empty() {
                return;
            }
            match rest {
                [] => {
                    for &id in &frontier {
                        if let Some(alias) = local_name {
                            delta.insert_mod_edge(alias, id);
                        } else {
                            delta.merge_from(self.view_ns(viewer, id));
                        }
                    }
                    return;
                }
                [name] => {
                    for &id in &frontier {
                        let source = self.view_ns(viewer, id);
                        if source.crates.contains(*name)
                            && let Some(alias) = local_name
                        {
                            delta.crates.insert(alias.to_owned());
                        }
                        if source.traits.contains(*name)
                            && let Some(alias) = local_name
                        {
                            delta.traits.insert(alias.to_owned());
                        }
                        if let Some(targets) = source.mod_edges.get(*name) {
                            for &target in targets {
                                if let Some(alias) = local_name {
                                    delta.insert_mod_edge(alias, target);
                                } else {
                                    delta.merge_from(self.view_ns(viewer, target));
                                }
                            }
                        }
                    }
                    return;
                }
                [head, tail @ ..] => {
                    for &id in &frontier {
                        let source = self.view_ns(viewer, id);
                        if let [root, "JsonSchema"] = rest
                            && source.crates.contains(*root)
                            && let Some(alias) = local_name
                        {
                            delta.traits.insert(alias.to_owned());
                        }
                    }
                    let mut next = BTreeSet::new();
                    for &id in &frontier {
                        if let Some(targets) = self.view_ns(viewer, id).mod_edges.get(*head) {
                            next.extend(targets.iter().copied());
                        }
                    }
                    frontier = next;
                    rest = tail;
                }
            }
        }
    }
}

fn eval_direct_json_schema_binding(
    lookup: &JsonSchemaNs,
    leading_colon: bool,
    segs: &[&str],
    local_name: Option<&str>,
    delta: &mut JsonSchemaNs,
) {
    let is_schemars_root = |root: &str| {
        if leading_colon { root == "schemars" } else { lookup.crates.contains(root) }
    };
    match segs {
        [root] if is_schemars_root(root) => {
            if let Some(alias) = local_name {
                delta.crates.insert(alias.to_owned());
            }
        }
        [root, "JsonSchema"] if is_schemars_root(root) => {
            if let Some(alias) = local_name {
                delta.traits.insert(alias.to_owned());
            }
        }
        [.., "JsonSchema"] => {
            if let Some(alias) = local_name {
                delta.traits.insert(alias.to_owned());
            }
        }
        [item] if !leading_colon && lookup.traits.contains(*item) => {
            if let Some(alias) = local_name {
                delta.traits.insert(alias.to_owned());
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
struct JsonSchemaEnv<'a> {
    graph: &'a JsonSchemaScopeGraph,
    mod_id: usize,
}

impl JsonSchemaEnv<'_> {
    fn resolve_relative_root<'b>(self, segs: &'b [&'b str]) -> Option<(usize, &'b [&'b str])> {
        if let ["crate", rest @ ..] = segs {
            return Some((0, rest));
        }
        if let ["self", rest @ ..] = segs {
            return Some((self.mod_id, rest));
        }
        let super_count = segs.iter().take_while(|&&seg| seg == "super").count();
        if super_count > 0 {
            let target = self.graph.walk_super(self.mod_id, super_count)?;
            return Some((target, &segs[super_count..]));
        }
        Some((self.mod_id, segs))
    }
}

fn path_segments_are_json_schema(
    leading_colon: bool,
    segs: &[&str],
    env: JsonSchemaEnv<'_>,
) -> bool {
    if segs.last().copied() == Some("JsonSchema") {
        return true;
    }
    if !leading_colon {
        if let [single] = segs {
            return env.graph.nodes[env.mod_id].scope.traits.contains(*single);
        }
        if let Some((base_id, rel_segs)) = env.resolve_relative_root(segs) {
            let mut frontier = BTreeSet::from([base_id]);
            for split in 0..rel_segs.len() {
                let tail = &rel_segs[split..];
                if let [leaf] = tail
                    && frontier
                        .iter()
                        .any(|&id| env.graph.view_ns(env.mod_id, id).traits.contains(*leaf))
                {
                    return true;
                }
                let mut next = BTreeSet::new();
                for &id in &frontier {
                    if let Some(targets) =
                        env.graph.view_ns(env.mod_id, id).mod_edges.get(rel_segs[split])
                    {
                        next.extend(targets.iter().copied());
                    }
                }
                frontier = next;
                if frontier.is_empty() {
                    break;
                }
            }
        }
    }
    false
}

fn path_is_json_schema(path: &syn::Path, env: JsonSchemaEnv<'_>) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    path_segments_are_json_schema(path.leading_colon.is_some(), &seg_refs, env)
}

fn tokens_contain_cfg_ident(stream: TokenStream) -> bool {
    for tt in stream {
        match tt {
            TokenTree::Ident(id) if matches!(unraw_ident(&id).as_str(), "cfg" | "cfg_attr") => {
                return true;
            }
            TokenTree::Group(group) if tokens_contain_cfg_ident(group.stream()) => return true,
            _ => {}
        }
    }
    false
}

fn meta_has_cfg(meta: &syn::Meta) -> bool {
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if matches!(seg_refs.as_slice(), ["cfg"] | ["core" | "std", "cfg"]) {
        return true;
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let syn::Meta::List(list) = meta
    {
        let mut iter = list.tokens.clone().into_iter();
        for tt in &mut iter {
            if matches!(tt, TokenTree::Punct(ref p) if p.as_char() == ',') {
                break;
            }
        }
        let rest: TokenStream = iter.collect();
        let parser = syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated;
        return match syn::parse::Parser::parse2(parser, rest.clone()) {
            Ok(nested) => nested.iter().any(meta_has_cfg),
            Err(_) => tokens_contain_cfg_ident(rest),
        };
    }
    false
}

fn attrs_have_cfg(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| meta_has_cfg(&attr.meta))
}

fn impl_has_unconditional_schema_id(item_impl: &syn::ItemImpl) -> bool {
    item_impl.items.iter().any(|item| {
        if let syn::ImplItem::Fn(method) = item {
            unraw_ident(&method.sig.ident) == "schema_id" && !attrs_have_cfg(&method.attrs)
        } else {
            false
        }
    })
}

fn find_matching_angle_close(tokens: &[TokenTree], open_idx: usize) -> Option<usize> {
    let mut depth: usize = 0;
    let mut prev_dash = false;
    for (offset, tt) in tokens[open_idx..].iter().enumerate() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '<' => {
                depth += 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                if !prev_dash {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(open_idx + offset);
                    }
                }
                prev_dash = false;
            }
            TokenTree::Punct(p) => prev_dash = p.as_char() == '-',
            _ => prev_dash = false,
        }
    }
    None
}

fn token_generics_have_type_or_const(generic_tokens: &[TokenTree]) -> bool {
    let mut depth: usize = 0;
    let mut prev_dash = false;
    let mut param_start = 0usize;
    for (idx, tt) in generic_tokens.iter().enumerate() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '<' => {
                depth += 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                if !prev_dash {
                    depth = depth.saturating_sub(1);
                }
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == ',' && depth == 0 => {
                if let Some(first) = generic_tokens[param_start..idx].first()
                    && !matches!(first, TokenTree::Punct(q) if q.as_char() == '\'')
                {
                    return true;
                }
                param_start = idx + 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) => prev_dash = p.as_char() == '-',
            _ => prev_dash = false,
        }
    }
    generic_tokens[param_start..]
        .first()
        .is_some_and(|first| !matches!(first, TokenTree::Punct(q) if q.as_char() == '\''))
}

fn token_impl_body_has_unconditional_schema_id(body: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = body.into_iter().collect();
    let mut idx = 0;
    let mut pending_cfg = false;

    while idx < tokens.len() {
        match &tokens[idx..] {
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                let attr_cfg = match syn::parse2::<syn::Meta>(group.stream()) {
                    Ok(meta) => meta_has_cfg(&meta),
                    Err(_) => tokens_contain_cfg_ident(group.stream()),
                };
                pending_cfg |= attr_cfg;
                idx += 2;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(_), ..]
                if p.as_char() == '#' && bang.as_char() == '!' =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Ident(kw), TokenTree::Ident(fn_name), ..] if kw == "fn" => {
                if unraw_ident(fn_name) == "schema_id" && !pending_cfg {
                    return true;
                }
                idx += 2;
                continue;
            }
            [TokenTree::Punct(p), ..] if p.as_char() == ';' => {
                pending_cfg = false;
            }
            [TokenTree::Group(g), ..] if g.delimiter() == Delimiter::Brace => {
                pending_cfg = false;
            }
            _ => {}
        }
        idx += 1;
    }
    false
}

fn check_token_impl_missing_schema_id(
    impl_line: usize,
    after_impl: &[TokenTree],
    env: JsonSchemaEnv<'_>,
) -> Option<usize> {
    if !matches!(after_impl.first(), Some(TokenTree::Punct(p)) if p.as_char() == '<') {
        return None;
    }
    let close_idx = find_matching_angle_close(after_impl, 0)?;
    if !token_generics_have_type_or_const(&after_impl[1..close_idx]) {
        return None;
    }

    let mut cursor = close_idx + 1;
    let mut leading_colon = false;
    let mut trait_segs = Vec::new();
    if matches!(
        after_impl.get(cursor..cursor + 4),
        Some([
            TokenTree::Punct(dollar),
            TokenTree::Ident(kw),
            TokenTree::Punct(p1),
            TokenTree::Punct(p2),
        ]) if dollar.as_char() == '$'
            && unraw_ident(kw) == "crate"
            && p1.as_char() == ':'
            && p2.as_char() == ':'
    ) {
        trait_segs.push("crate".to_owned());
        cursor += 4;
    } else if matches!(
        after_impl.get(cursor..cursor + 2),
        Some([TokenTree::Punct(p1), TokenTree::Punct(p2)])
            if p1.as_char() == ':' && p2.as_char() == ':'
    ) {
        leading_colon = true;
        cursor += 2;
    }
    while cursor < after_impl.len() {
        match &after_impl[cursor] {
            TokenTree::Ident(id) if id == "for" => {
                cursor += 1;
                break;
            }
            TokenTree::Ident(id) => {
                trait_segs.push(unraw_ident(id));
                cursor += 1;
                if matches!(after_impl.get(cursor), Some(TokenTree::Punct(p)) if p.as_char() == '<')
                    && let Some(end) = find_matching_angle_close(after_impl, cursor)
                {
                    cursor = end + 1;
                }
                if matches!(
                    after_impl.get(cursor..cursor + 2),
                    Some([TokenTree::Punct(p1), TokenTree::Punct(p2)])
                        if p1.as_char() == ':' && p2.as_char() == ':'
                ) {
                    cursor += 2;
                }
            }
            TokenTree::Punct(p) if p.as_char() == ';' => return None,
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => return None,
            _ => return None,
        }
    }

    let seg_refs: Vec<&str> = trait_segs.iter().map(String::as_str).collect();
    if seg_refs.is_empty() || !path_segments_are_json_schema(leading_colon, &seg_refs, env) {
        return None;
    }

    let mut angle_depth: usize = 0;
    let mut prev_dash = false;
    for tt in &after_impl[cursor..] {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '<' => {
                angle_depth += 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                if !prev_dash {
                    angle_depth = angle_depth.saturating_sub(1);
                }
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == ';' && angle_depth == 0 => return None,
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace && angle_depth == 0 => {
                return (!token_impl_body_has_unconditional_schema_id(g.stream()))
                    .then_some(impl_line);
            }
            TokenTree::Punct(p) => prev_dash = p.as_char() == '-',
            _ => prev_dash = false,
        }
    }
    None
}

fn body_forwards_json_schema_impl(
    stream: TokenStream,
    bindings: &BTreeMap<String, BTreeSet<String>>,
) -> bool {
    let mut has_impl_kw = false;
    let mut uses_any_bound_var = false;
    let mut forwards_arbitrary = false;
    scan_json_schema_macro_body(
        stream,
        bindings,
        &mut has_impl_kw,
        &mut uses_any_bound_var,
        &mut forwards_arbitrary,
    );
    forwards_arbitrary || (has_impl_kw && uses_any_bound_var)
}

fn scan_json_schema_macro_body(
    stream: TokenStream,
    bindings: &BTreeMap<String, BTreeSet<String>>,
    has_impl_kw: &mut bool,
    uses_any_bound_var: &mut bool,
    forwards_arbitrary: &mut bool,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [TokenTree::Punct(dollar), TokenTree::Ident(var), ..] if dollar.as_char() == '$' => {
                let var_name = unraw_ident(var);
                if let Some(kinds) = bindings.get(&var_name) {
                    *uses_any_bound_var = true;
                    if kinds.iter().any(|k| {
                        matches!(
                            k.as_str(),
                            "tt" | "item" | "stmt" | "block" | "expr" | "expr_2021"
                        )
                    }) {
                        *forwards_arbitrary = true;
                    }
                }
                i += 2;
                continue;
            }
            [TokenTree::Ident(id), ..] if id == "impl" => {
                *has_impl_kw = true;
            }
            [TokenTree::Group(group), ..] => {
                scan_json_schema_macro_body(
                    group.stream(),
                    bindings,
                    has_impl_kw,
                    uses_any_bound_var,
                    forwards_arbitrary,
                );
            }
            _ => {}
        }
        i += 1;
    }
}

fn macro_rules_forwards_json_schema_impl(stream: TokenStream) -> bool {
    extract_macro_rules_arms(stream).into_iter().any(|(matcher, body)| {
        let mut bindings = BTreeMap::new();
        collect_matcher_metavars(matcher, &mut bindings);
        body_forwards_json_schema_impl(body, &bindings)
    })
}

fn find_missing_schema_id_in_tokens(
    stream: TokenStream,
    enclosing: JsonSchemaEnv<'_>,
) -> Option<usize> {
    if let Ok(parsed) = syn::parse2::<syn::File>(stream.clone()) {
        let item_refs: Vec<&syn::Item> = parsed.items.iter().collect();
        let (forked, local_id) = enclosing.graph.fork_with_items(enclosing.mod_id, &item_refs);
        let env = JsonSchemaEnv { graph: &forked, mod_id: local_id };
        return find_missing_schema_id_in_items(&parsed.items, env);
    }

    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let local_bindings = collect_token_use_bindings(&tokens);
    let forked_storage;
    let env = if local_bindings.is_empty() {
        enclosing
    } else {
        let (forked, local_id) =
            enclosing.graph.fork_with_bindings(enclosing.mod_id, local_bindings);
        forked_storage = forked;
        JsonSchemaEnv { graph: &forked_storage, mod_id: local_id }
    };

    let mut idx = 0;
    while idx < tokens.len() {
        match &tokens[idx..] {
            [
                TokenTree::Ident(kw),
                TokenTree::Punct(bang),
                TokenTree::Ident(_name),
                TokenTree::Group(rules_group),
                ..,
            ] if unraw_ident(kw) == "macro_rules" && bang.as_char() == '!' => {
                if let Some(line) = extract_macro_rules_expansion_bodies(rules_group.stream())
                    .into_iter()
                    .find_map(|body| find_missing_schema_id_in_tokens(body, env))
                {
                    return Some(line);
                }
                idx += 4;
                continue;
            }
            [TokenTree::Ident(id), TokenTree::Punct(bang), TokenTree::Group(_), ..]
                if bang.as_char() == '!'
                    && (matches!(unraw_ident(id).as_str(), "stringify" | "concat")
                        || ((idx < 2
                            || !matches!(
                                &tokens[idx - 2..idx],
                                [TokenTree::Punct(p1), TokenTree::Punct(p2)]
                                    if p1.as_char() == ':' && p2.as_char() == ':'
                            ))
                            && env.graph.is_non_forwarding_macro_name(&unraw_ident(id)))) =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Ident(id), after @ ..] if id == "impl" => {
                if let Some(line) =
                    check_token_impl_missing_schema_id(id.span().start().line, after, env)
                {
                    return Some(line);
                }
            }
            [TokenTree::Group(group), ..] => {
                if let Some(line) = find_missing_schema_id_in_tokens(group.stream(), env) {
                    return Some(line);
                }
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

fn find_missing_schema_id_in_macro(
    mac: &syn::Macro,
    enclosing: JsonSchemaEnv<'_>,
) -> Option<usize> {
    if is_inert_macro_path(&mac.path) {
        return None;
    }
    if is_macro_rules_path(&mac.path) {
        return extract_macro_rules_expansion_bodies(mac.tokens.clone())
            .into_iter()
            .find_map(|body| find_missing_schema_id_in_tokens(body, enclosing));
    }
    if enclosing.graph.is_non_forwarding_macro_path(&mac.path) {
        return None;
    }
    find_missing_schema_id_in_tokens(mac.tokens.clone(), enclosing)
}

struct JsonSchemaExprVisitor<'a> {
    env: JsonSchemaEnv<'a>,
    found_line: Option<usize>,
}

impl<'ast> syn::visit::Visit<'ast> for JsonSchemaExprVisitor<'_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.found_line.is_some() {
            return;
        }
        self.found_line = find_missing_schema_id_in_block(block, self.env);
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.found_line.is_some() {
            return;
        }
        self.found_line = find_missing_schema_id_in_items(std::slice::from_ref(item), self.env);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.found_line.is_some() {
            return;
        }
        self.found_line = find_missing_schema_id_in_macro(mac, self.env);
    }
}

fn find_missing_schema_id_in_expr(expr: &syn::Expr, env: JsonSchemaEnv<'_>) -> Option<usize> {
    let mut visitor = JsonSchemaExprVisitor { env, found_line: None };
    syn::visit::visit_expr(&mut visitor, expr);
    visitor.found_line
}

fn find_missing_schema_id_in_items(items: &[syn::Item], env: JsonSchemaEnv<'_>) -> Option<usize> {
    for item in items {
        match item {
            syn::Item::Impl(item_impl) => {
                let has_type_or_const_param = item_impl.generics.params.iter().any(|param| {
                    matches!(param, syn::GenericParam::Type(_) | syn::GenericParam::Const(_))
                });
                if has_type_or_const_param
                    && let Some((trait_path, _)) = &item_impl.trait_
                    && path_is_json_schema(trait_path, env)
                    && !impl_has_unconditional_schema_id(item_impl)
                {
                    return Some(item_impl.impl_token.span.start().line);
                }
                for impl_item in &item_impl.items {
                    match impl_item {
                        syn::ImplItem::Fn(method) => {
                            if let Some(line) = find_missing_schema_id_in_block(&method.block, env)
                            {
                                return Some(line);
                            }
                        }
                        syn::ImplItem::Const(c) => {
                            if let Some(line) = find_missing_schema_id_in_expr(&c.expr, env) {
                                return Some(line);
                            }
                        }
                        syn::ImplItem::Macro(m) => {
                            if let Some(line) = find_missing_schema_id_in_macro(&m.mac, env) {
                                return Some(line);
                            }
                        }
                        _ => {}
                    }
                }
            }
            syn::Item::Trait(item_trait) => {
                for trait_item in &item_trait.items {
                    match trait_item {
                        syn::TraitItem::Fn(method) => {
                            if let Some(body) = &method.default
                                && let Some(line) = find_missing_schema_id_in_block(body, env)
                            {
                                return Some(line);
                            }
                        }
                        syn::TraitItem::Const(c) => {
                            if let Some((_, expr)) = &c.default
                                && let Some(line) = find_missing_schema_id_in_expr(expr, env)
                            {
                                return Some(line);
                            }
                        }
                        syn::TraitItem::Macro(m) => {
                            if let Some(line) = find_missing_schema_id_in_macro(&m.mac, env) {
                                return Some(line);
                            }
                        }
                        _ => {}
                    }
                }
            }
            syn::Item::Mod(item_mod) => {
                if let Some((_, mod_items)) = &item_mod.content {
                    let name = unraw_ident(&item_mod.ident);
                    if let Some(&child_id) = env.graph.nodes[env.mod_id].inline_children.get(&name)
                    {
                        let child_env = JsonSchemaEnv { graph: env.graph, mod_id: child_id };
                        if let Some(line) = find_missing_schema_id_in_items(mod_items, child_env) {
                            return Some(line);
                        }
                    }
                }
            }
            syn::Item::Fn(item_fn) => {
                if let Some(line) = find_missing_schema_id_in_block(&item_fn.block, env) {
                    return Some(line);
                }
            }
            syn::Item::Const(item_const) => {
                if let Some(line) = find_missing_schema_id_in_expr(&item_const.expr, env) {
                    return Some(line);
                }
            }
            syn::Item::Static(item_static) => {
                if let Some(line) = find_missing_schema_id_in_expr(&item_static.expr, env) {
                    return Some(line);
                }
            }
            syn::Item::Macro(item_macro) => {
                if let Some(line) = find_missing_schema_id_in_macro(&item_macro.mac, env) {
                    return Some(line);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_missing_schema_id_in_block(
    block: &syn::Block,
    enclosing: JsonSchemaEnv<'_>,
) -> Option<usize> {
    let local_items: Vec<&syn::Item> = block
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            syn::Stmt::Item(item) => Some(item),
            _ => None,
        })
        .collect();
    let forked_storage;
    let env = if items_affect_local_scope(&local_items) {
        let (forked, block_id) = enclosing.graph.fork_with_items(enclosing.mod_id, &local_items);
        forked_storage = forked;
        JsonSchemaEnv { graph: &forked_storage, mod_id: block_id }
    } else {
        enclosing
    };
    for stmt in &block.stmts {
        match stmt {
            syn::Stmt::Item(item) => {
                if let Some(line) = find_missing_schema_id_in_items(std::slice::from_ref(item), env)
                {
                    return Some(line);
                }
            }
            syn::Stmt::Local(local) => {
                if let Some(init) = &local.init {
                    if let Some(line) = find_missing_schema_id_in_expr(&init.expr, env) {
                        return Some(line);
                    }
                    if let Some((_, diverge)) = &init.diverge
                        && let Some(line) = find_missing_schema_id_in_expr(diverge, env)
                    {
                        return Some(line);
                    }
                }
            }
            syn::Stmt::Expr(expr, _) => {
                if let Some(line) = find_missing_schema_id_in_expr(expr, env) {
                    return Some(line);
                }
            }
            syn::Stmt::Macro(stmt_mac) => {
                if let Some(line) = find_missing_schema_id_in_macro(&stmt_mac.mac, env) {
                    return Some(line);
                }
            }
        }
    }
    None
}

fn load_json_schema_module_files(
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
    items: &[syn::Item],
    path_attr_dir: &Path,
    submod_dir: &Path,
    visited_files: &mut BTreeSet<PathBuf>,
    loaded: &mut Vec<(usize, PathBuf, syn::File)>,
) -> Result<(), String> {
    let bindings = collect_item_use_bindings(items.iter());
    graph.nodes[mod_id].bindings.extend(bindings);
    for item in items {
        graph.record_item_macro_rules(item);
        let syn::Item::Mod(m) = item else {
            continue;
        };
        let name = unraw_ident(&m.ident);
        if let Some((_, mod_items)) = &m.content {
            let child_id = graph.nodes.len();
            graph.nodes.push(JsonSchemaModuleNode {
                parent: Some(mod_id),
                bindings: Vec::new(),
                scope: JsonSchemaNs::with_root_schemars(),
                exports: JsonSchemaNs::default(),
                inline_children: BTreeMap::new(),
            });
            graph.nodes[mod_id].inline_children.insert(name.clone(), child_id);
            graph.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
            if !matches!(m.vis, syn::Visibility::Inherited) {
                graph.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
            }
            let inner_dir = extract_mod_path_attr(&m.attrs)
                .map_or_else(|| submod_dir.join(&name), |rel| path_attr_dir.join(rel));
            load_json_schema_module_files(
                graph,
                child_id,
                mod_items,
                &inner_dir,
                &inner_dir,
                visited_files,
                loaded,
            )?;
        } else if let Some((mod_file, is_path_attr)) =
            resolve_out_of_line_mod_file(m, path_attr_dir, submod_dir)
        {
            let canonical = fs::canonicalize(&mod_file).unwrap_or_else(|_| mod_file.clone());
            if !visited_files.insert(canonical) {
                continue;
            }
            let content = fs::read_to_string(&mod_file)
                .map_err(|err| format!("failed to read `{}`: {err}", mod_file.display()))?;
            let parsed = syn::parse_file(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", mod_file.display()))?;
            let child_id = graph.nodes.len();
            graph.nodes.push(JsonSchemaModuleNode {
                parent: Some(mod_id),
                bindings: Vec::new(),
                scope: JsonSchemaNs::with_root_schemars(),
                exports: JsonSchemaNs::default(),
                inline_children: BTreeMap::new(),
            });
            graph.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
            if !matches!(m.vis, syn::Visibility::Inherited) {
                graph.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
            }
            let (child_path_dir, child_submod_dir) = module_search_dirs(&mod_file, is_path_attr);
            load_json_schema_module_files(
                graph,
                child_id,
                &parsed.items,
                &child_path_dir,
                &child_submod_dir,
                visited_files,
                loaded,
            )?;
            loaded.push((child_id, mod_file, parsed));
        }
    }
    Ok(())
}

#[cfg(test)]
fn find_generic_json_schema_impl_missing_schema_id(source: &str) -> Result<Option<usize>, String> {
    let parsed = syn::parse_file(source).map_err(|err| err.to_string())?;
    let graph = JsonSchemaScopeGraph::from_items(&parsed.items);
    let root_env = JsonSchemaEnv { graph: &graph, mod_id: 0 };
    Ok(find_missing_schema_id_in_items(&parsed.items, root_env))
}

/// Enforce that every `.github/workflows/*.yml` and `.yaml` file pins every
/// external `uses:` action to a 40-character commit SHA with a version comment
/// and contains zero `-latest` runner tags.
pub(crate) fn check_github_workflows_pinned(repo_root: &Path) -> Result<(), String> {
    let workflows_dir = repo_root.join(".github/workflows");
    if !workflows_dir.is_dir() {
        return Err(format!(
            "missing GitHub Actions workflows directory `{}`",
            workflows_dir.display()
        ));
    }

    let mut files = Vec::new();
    collect_files(&workflows_dir, &mut files)?;
    files.sort();

    let workflow_files: Vec<_> = files
        .into_iter()
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml")
            })
        })
        .collect();

    if workflow_files.is_empty() {
        return Err(format!(
            "no `.yml` or `.yaml` workflow files found under `{}`",
            workflows_dir.display()
        ));
    }

    for file in workflow_files {
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        if let Some(reason) = find_workflow_pinning_violation(&content) {
            return Err(format!("workflow pinning violation in `{}`: {reason}", file.display()));
        }
    }

    Ok(())
}

fn split_yaml_comment(line: &str) -> (&str, Option<&str>) {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b'#' if idx == 0 || bytes[idx - 1].is_ascii_whitespace() => {
                return (&line[..idx], Some(&line[idx + 1..]));
            }
            _ => {}
        }
    }
    (line, None)
}

fn is_valid_semver_numeric_id(seg: &str) -> bool {
    !seg.is_empty()
        && seg.bytes().all(|b| b.is_ascii_digit())
        && (seg.len() == 1 || !seg.starts_with('0'))
}

fn is_valid_semver_dotted_ids(part: &str, reject_numeric_leading_zeros: bool) -> bool {
    !part.is_empty()
        && part.split('.').all(|seg| {
            !seg.is_empty()
                && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && seg.bytes().any(|b| b.is_ascii_alphanumeric())
                && (!reject_numeric_leading_zeros
                    || !seg.bytes().all(|b| b.is_ascii_digit())
                    || seg.len() == 1
                    || !seg.starts_with('0'))
        })
}

/// Validates a trailing `# v<version>` comment on a pinned GitHub Action `uses:`.
///
/// Accepts strict `vX.Y.Z` `SemVer` (with optional prerelease and build metadata) as well
/// as major-only `vX` and major.minor `vX.Y` tags used by upstream actions that do not
/// publish patch tags (such as `dtolnay/rust-toolchain` `# v1`). Rejects leading zeros
/// in core and numeric prerelease identifiers per `SemVer` 2.0.0.
fn is_version_comment(comment: &str) -> bool {
    let Some(first) = comment.split_whitespace().next() else {
        return false;
    };
    let Some(after_v) = first.strip_prefix('v') else {
        return false;
    };
    let (without_build, build) = match after_v.split_once('+') {
        Some((head, tail)) => (head, Some(tail)),
        None => (after_v, None),
    };
    let (core, prerelease) = match without_build.split_once('-') {
        Some((head, tail)) => (head, Some(tail)),
        None => (without_build, None),
    };
    let core_parts: Vec<&str> = core.split('.').collect();
    let has_suffix = prerelease.is_some() || build.is_some();
    let core_len_valid =
        if has_suffix { core_parts.len() == 3 } else { (1..=3).contains(&core_parts.len()) };
    let core_valid =
        core_len_valid && core_parts.iter().all(|part| is_valid_semver_numeric_id(part));
    let prerelease_valid = prerelease.is_none_or(|p| is_valid_semver_dotted_ids(p, true));
    let build_valid = build.is_none_or(|b| is_valid_semver_dotted_ids(b, false));
    core_valid && prerelease_valid && build_valid
}

fn validate_uses_pin(line_no: usize, value: &str, comment_part: Option<&str>) -> Option<String> {
    let value = value.trim();
    if value.starts_with("./") {
        return None;
    }
    let Some((action, git_ref)) = value.rsplit_once('@') else {
        return Some(format!("line {line_no}: `uses: {value}` is missing `@<40-char-sha>` pin"));
    };
    if action.is_empty() || git_ref.len() != 40 || !git_ref.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("line {line_no}: `uses: {value}` must pin a 40-character commit SHA"));
    }
    if !comment_part.is_some_and(is_version_comment) {
        return Some(format!(
            "line {line_no}: `uses: {value}` must include a trailing `# v<version>` comment"
        ));
    }
    None
}

fn find_latest_tag_violation(line_no: usize, text: &str) -> Option<String> {
    for raw_token in text
        .split(|c: char| c.is_whitespace() || matches!(c, '[' | ']' | '{' | '}' | ',' | '"' | '\''))
    {
        let token = raw_token.trim_end_matches(':');
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower.ends_with("-latest") || lower.ends_with(":latest") {
            return Some(format!(
                "line {line_no}: forbidden floating `latest` runner or image tag `{token}`"
            ));
        }
    }
    None
}

#[derive(Debug)]
enum YamlFrame {
    Sequence,
    Mapping { expecting_key: bool, current_key: Option<(String, usize)> },
}

fn is_mapping_key(frame: &YamlFrame, expected: &str) -> bool {
    matches!(
        frame,
        YamlFrame::Mapping { current_key: Some((key, _)), .. } if key == expected
    )
}

fn is_any_mapping_key(frame: &YamlFrame) -> bool {
    matches!(frame, YamlFrame::Mapping { current_key: Some(_), .. })
}

fn is_exempt_display_or_run_path(frames: &[YamlFrame]) -> bool {
    match frames {
        // Workflow display name: `name: ...`
        [f0] => is_mapping_key(f0, "name"),
        // Job display name: `jobs.<job_id>.name: ...`
        [f0, f1, f2] => {
            is_mapping_key(f0, "jobs") && is_any_mapping_key(f1) && is_mapping_key(f2, "name")
        }
        // Composite action step display name or script: `runs.steps[*].(name|run): ...`
        [f0, f1, YamlFrame::Sequence, f3] => {
            is_mapping_key(f0, "runs")
                && is_mapping_key(f1, "steps")
                && (is_mapping_key(f3, "name") || is_mapping_key(f3, "run"))
        }
        // Workflow job step display name or script: `jobs.<job_id>.steps[*].(name|run): ...`
        [f0, f1, f2, YamlFrame::Sequence, f4] => {
            is_mapping_key(f0, "jobs")
                && is_any_mapping_key(f1)
                && is_mapping_key(f2, "steps")
                && (is_mapping_key(f4, "name") || is_mapping_key(f4, "run"))
        }
        _ => false,
    }
}

struct WorkflowPinningVisitor<'a> {
    lines: Vec<&'a str>,
    frames: Vec<YamlFrame>,
    scalar_anchors: BTreeMap<usize, String>,
    violation: Option<String>,
}

impl<'a> WorkflowPinningVisitor<'a> {
    fn new(workflow_yaml: &'a str) -> Self {
        Self {
            lines: workflow_yaml.lines().collect(),
            frames: Vec::new(),
            scalar_anchors: BTreeMap::new(),
            violation: None,
        }
    }

    fn comment_on_line(&self, line_no: usize) -> Option<&'a str> {
        let line = self.lines.get(line_no.checked_sub(1)?)?;
        split_yaml_comment(line).1
    }

    fn current_mapping_key(&self) -> Option<(&str, usize)> {
        match self.frames.last() {
            Some(YamlFrame::Mapping {
                expecting_key: false,
                current_key: Some((key, key_line)),
            }) => Some((key.as_str(), *key_line)),
            _ => None,
        }
    }

    fn finish_parent_entry(&mut self) {
        if let Some(YamlFrame::Mapping { expecting_key, current_key }) = self.frames.last_mut() {
            *expecting_key = !*expecting_key;
            *current_key = None;
        }
    }

    fn inspect_scalar_value(&mut self, value: &str, line_no: usize) {
        if let Some((key, key_line)) = self.current_mapping_key()
            && key == "uses"
        {
            let comment = self.comment_on_line(line_no).or_else(|| self.comment_on_line(key_line));
            if let Some(err) = validate_uses_pin(line_no, value, comment) {
                self.violation = Some(err);
                return;
            }
        }
        if !is_exempt_display_or_run_path(&self.frames)
            && let Some(err) = find_latest_tag_violation(line_no, value)
        {
            self.violation = Some(err);
        }
    }

    fn handle_scalar_or_alias(&mut self, value: Option<String>, line_no: usize) {
        if let Some(YamlFrame::Mapping { expecting_key, current_key }) = self.frames.last_mut()
            && *expecting_key
        {
            *current_key = value.map(|key| (key, line_no));
            *expecting_key = false;
            return;
        }
        if let Some(val) = value {
            self.inspect_scalar_value(&val, line_no);
        }
        if let Some(YamlFrame::Mapping { expecting_key, current_key }) = self.frames.last_mut() {
            *expecting_key = true;
            *current_key = None;
        }
    }
}

impl MarkedEventReceiver for WorkflowPinningVisitor<'_> {
    fn on_event(&mut self, ev: Event, mark: Marker) {
        if self.violation.is_some() {
            return;
        }
        let line_no = mark.line().max(1);
        match ev {
            Event::DocumentStart => {
                self.frames.clear();
                self.scalar_anchors.clear();
            }
            Event::MappingStart(_, _) => {
                self.frames.push(YamlFrame::Mapping { expecting_key: true, current_key: None });
            }
            Event::SequenceStart(_, _) => {
                self.frames.push(YamlFrame::Sequence);
            }
            Event::MappingEnd | Event::SequenceEnd => {
                self.frames.pop();
                self.finish_parent_entry();
            }
            Event::Scalar(value, _, anchor_id, _) => {
                if anchor_id != 0 {
                    self.scalar_anchors.insert(anchor_id, value.clone());
                }
                self.handle_scalar_or_alias(Some(value), line_no);
            }
            Event::Alias(anchor_id) => {
                let value = self.scalar_anchors.get(&anchor_id).cloned();
                self.handle_scalar_or_alias(value, line_no);
            }
            Event::Nothing | Event::StreamStart | Event::StreamEnd | Event::DocumentEnd => {}
        }
    }
}

fn find_workflow_pinning_violation(workflow_yaml: &str) -> Option<String> {
    let mut visitor = WorkflowPinningVisitor::new(workflow_yaml);
    let mut parser = Parser::new_from_str(workflow_yaml);
    if let Err(err) = parser.load(&mut visitor, true) {
        if let Some(violation) = visitor.violation {
            return Some(violation);
        }
        let line_no = err.marker().line().max(1);
        return Some(format!("line {line_no}: invalid workflow YAML: {}", err.info()));
    }
    visitor.violation
}

#[derive(Debug, PartialEq, Eq)]
struct SkillFrontmatter {
    name: String,
    description: String,
}

fn parse_skill_frontmatter(markdown: &str) -> Result<SkillFrontmatter, String> {
    let mut lines = markdown.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Err("missing opening `---` YAML frontmatter delimiter on line 1".to_owned());
    }

    let mut yaml_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        yaml_lines.push(line);
    }
    if !closed {
        return Err("missing closing `---` YAML frontmatter delimiter".to_owned());
    }

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut i = 0;
    while i < yaml_lines.len() {
        let line = yaml_lines[i];
        if line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some((raw_key, raw_val)) = line.split_once(':') {
            let key = raw_key.trim();
            let val = raw_val.trim();
            let parsed_val = if matches!(val, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
                let mut block = Vec::new();
                i += 1;
                while i < yaml_lines.len() {
                    let next = yaml_lines[i];
                    if next.starts_with(' ') || next.starts_with('\t') {
                        let trimmed = next.trim();
                        if !trimmed.is_empty() {
                            block.push(trimmed);
                        }
                        i += 1;
                    } else if next.trim().is_empty() {
                        i += 1;
                    } else {
                        break;
                    }
                }
                block.join(" ")
            } else {
                i += 1;
                val.trim_matches('"').trim_matches('\'').trim().to_owned()
            };

            match key {
                "name" if !parsed_val.is_empty() => name = Some(parsed_val),
                "description" if !parsed_val.is_empty() => description = Some(parsed_val),
                _ => {}
            }
            continue;
        }
        i += 1;
    }

    let name = name.ok_or_else(|| "missing non-empty `name` field".to_owned())?;
    let description =
        description.ok_or_else(|| "missing non-empty `description` field".to_owned())?;
    Ok(SkillFrontmatter { name, description })
}

fn extract_relative_markdown_links(markdown: &str) -> Vec<(usize, String)> {
    let mut links = Vec::new();
    let mut in_fence = false;

    for (line_idx, raw_line) in markdown.lines().enumerate() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        let bytes = raw_line.as_bytes();
        let mut i = 0;
        let mut in_inline_code = false;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                in_inline_code = !in_inline_code;
                i += 1;
                continue;
            }
            if !in_inline_code
                && bytes[i] == b']'
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'('
                && let Some(close_rel) = raw_line[i + 2..].find(')')
            {
                let raw_target = &raw_line[i + 2..i + 2 + close_rel];
                if let Some(local_path) = normalize_relative_link_target(raw_target) {
                    links.push((line_idx + 1, local_path));
                }
                i = i + 2 + close_rel + 1;
                continue;
            }
            i += 1;
        }
    }

    links
}

fn normalize_relative_link_target(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_title = if let Some(inner) = trimmed.strip_prefix('<') {
        inner.split('>').next().unwrap_or("")
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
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
    let path_only =
        without_title.split('#').next().unwrap_or("").split('?').next().unwrap_or("").trim();
    if path_only.is_empty() { None } else { Some(path_only.to_owned()) }
}

/// Enforce strict bidirectional `@TAG` parity between `spec/features/*.feature`
/// and executable Rust tests (`#[test]` or `proptest!`) under `crates/` and `apps/`:
///
/// - No duplicate `@TAG` declarations across `spec/features/*.feature`.
/// - Every declared `@TAG` must be bound on/above or inside an executable
///   `#[test]` function or `proptest!` test invocation in `crates/` or `apps/`
///   (stray file-header comments or non-test helpers do not satisfy binding).
/// - Every `@TAG` referenced anywhere in `crates/` or `apps/` must exist in
///   `spec/features/*.feature`.
pub(crate) fn check_gherkin_scenario_tag_parity(repo_root: &Path) -> Result<(), String> {
    let features_dir = repo_root.join("spec/features");
    let mut feature_files = Vec::new();
    collect_files(&features_dir, &mut feature_files)?;
    feature_files.sort();

    let mut declared: BTreeMap<String, String> = BTreeMap::new();
    for file in feature_files {
        if file.extension().and_then(|e| e.to_str()) != Some("feature") {
            continue;
        }
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        for (line_idx, line) in content.lines().enumerate() {
            if !line.trim_start().starts_with('@') {
                continue;
            }
            for tag in extract_scenario_tags(line) {
                let loc = format!("{}:{}", file.display(), line_idx + 1);
                if let Some(prev_loc) = declared.insert(tag.clone(), loc.clone()) {
                    return Err(format!(
                        "duplicate Gherkin scenario tag `{tag}` declared at `{loc}` (previously at `{prev_loc}`)"
                    ));
                }
            }
        }
    }

    let mut referenced_anywhere: BTreeMap<String, String> = BTreeMap::new();
    let mut bound_executable: BTreeMap<String, String> = BTreeMap::new();
    for root in ["crates", "apps"] {
        let mut rs_files = Vec::new();
        collect_files(&repo_root.join(root), &mut rs_files)?;
        rs_files.sort();
        for file in rs_files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            let mut file_tags: Vec<(usize, String)> = Vec::new();
            for (line_idx, line) in content.lines().enumerate() {
                for tag in extract_scenario_tags(line) {
                    let line_no = line_idx + 1;
                    let loc = format!("{}:{line_no}", file.display());
                    referenced_anywhere.entry(tag.clone()).or_insert(loc);
                    file_tags.push((line_no, tag));
                }
            }
            if file_tags.is_empty() {
                continue;
            }
            let exec_ranges = collect_executable_test_line_ranges(&content).map_err(|err| {
                format!("failed to parse `{}` for executable @TAG bindings: {err}", file.display())
            })?;
            for (line_no, tag) in file_tags {
                if exec_ranges.iter().any(|&(start, end)| line_no >= start && line_no <= end) {
                    let loc = format!("{}:{line_no}", file.display());
                    bound_executable.entry(tag).or_insert(loc);
                }
            }
        }
    }

    for (tag, ref_loc) in &referenced_anywhere {
        if !declared.contains_key(tag) {
            return Err(format!(
                "orphaned Gherkin scenario tag `{tag}` referenced at `{ref_loc}` is not declared in `spec/features/*.feature`"
            ));
        }
    }

    for (tag, decl_loc) in &declared {
        if !bound_executable.contains_key(tag) {
            if let Some(non_exec_loc) = referenced_anywhere.get(tag) {
                return Err(format!(
                    "unbound Gherkin scenario tag `{tag}` declared at `{decl_loc}` only appears outside executable `#[test]` / `proptest!` items (e.g. `{non_exec_loc}`)"
                ));
            }
            return Err(format!(
                "unbound Gherkin scenario tag `{tag}` declared at `{decl_loc}` has no executable `#[test]` or `proptest!` binding in `crates/` or `apps/`"
            ));
        }
    }

    Ok(())
}

fn is_test_attr_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    matches!(seg_refs.as_slice(), ["test"] | ["core" | "std", "prelude", _, "test"])
}

fn meta_contains_test_attr(meta: &syn::Meta) -> bool {
    if let syn::Meta::Path(path) = meta {
        return is_test_attr_path(path);
    }
    if let syn::Meta::List(list) = meta {
        let segs: Vec<String> =
            list.path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
        if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"]) {
            let mut iter = list.tokens.clone().into_iter();
            for tt in &mut iter {
                if matches!(tt, TokenTree::Punct(ref p) if p.as_char() == ',') {
                    break;
                }
            }
            let rest: TokenStream = iter.collect();
            let parser = syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated;
            if let Ok(nested) = syn::parse::Parser::parse2(parser, rest) {
                return nested.iter().any(meta_contains_test_attr);
            }
        }
    }
    false
}

fn attrs_contain_test_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| meta_contains_test_attr(&attr.meta))
}

fn token_stream_has_proptest_test_fn(stream: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut saw_test_attr = false;
    let mut saw_fn = false;
    let mut idx = 0;
    while idx < tokens.len() {
        match &tokens[idx..] {
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                if let Ok(meta) = syn::parse2::<syn::Meta>(group.stream())
                    && meta_contains_test_attr(&meta)
                {
                    saw_test_attr = true;
                }
                idx += 2;
            }
            [TokenTree::Ident(ident), ..] if unraw_ident(ident) == "fn" => {
                saw_fn = true;
                idx += 1;
            }
            _ => {
                idx += 1;
            }
        }
    }
    saw_test_attr && saw_fn
}

fn is_executable_proptest_macro(mac: &syn::Macro) -> bool {
    let is_proptest_path =
        mac.path.segments.last().is_some_and(|seg| unraw_ident(&seg.ident) == "proptest");
    is_proptest_path && token_stream_has_proptest_test_fn(mac.tokens.clone())
}

fn extend_upward_preceding_comments(lines: &[&str], first_line: usize) -> usize {
    let mut cur = first_line;
    while cur > 1 {
        let prev = lines[cur - 2].trim();
        if prev.is_empty() || prev.starts_with("//!") || prev.starts_with("/*!") {
            break;
        }
        if prev.starts_with("//") {
            cur -= 1;
            continue;
        }
        if prev.ends_with("*/") {
            let mut probe = cur - 1;
            let mut found_open = None;
            while probe >= 1 {
                let candidate = lines[probe - 1].trim();
                if candidate.starts_with("/*!") {
                    return cur;
                }
                if candidate.contains("/*") {
                    found_open = Some(probe);
                    break;
                }
                probe -= 1;
            }
            if let Some(open_line) = found_open {
                cur = open_line;
                continue;
            }
        }
        break;
    }
    cur
}

struct ExecutableTestSpanCollector<'a> {
    lines: &'a [&'a str],
    ranges: Vec<(usize, usize)>,
}

impl<'ast> Visit<'ast> for ExecutableTestSpanCollector<'_> {
    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if attrs_contain_test_attr(&item.attrs) {
            let mut start = item.sig.fn_token.span().start().line;
            for attr in &item.attrs {
                start = start.min(attr.span().start().line);
            }
            let start = extend_upward_preceding_comments(self.lines, start);
            let end = item.block.brace_token.span.close().end().line;
            self.ranges.push((start, end));
        }
        visit::visit_item_fn(self, item);
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if is_executable_proptest_macro(&item.mac) {
            let mut start = item.mac.path.span().start().line;
            for attr in &item.attrs {
                start = start.min(attr.span().start().line);
            }
            let start = extend_upward_preceding_comments(self.lines, start);
            let end = item.span().end().line;
            self.ranges.push((start, end));
        }
        visit::visit_item_macro(self, item);
    }

    fn visit_stmt_macro(&mut self, stmt: &'ast syn::StmtMacro) {
        if is_executable_proptest_macro(&stmt.mac) {
            let mut start = stmt.mac.path.span().start().line;
            for attr in &stmt.attrs {
                start = start.min(attr.span().start().line);
            }
            let start = extend_upward_preceding_comments(self.lines, start);
            let end = stmt.span().end().line;
            self.ranges.push((start, end));
        }
        visit::visit_stmt_macro(self, stmt);
    }
}

fn collect_executable_test_line_ranges(source: &str) -> Result<Vec<(usize, usize)>, String> {
    let file = syn::parse_file(source).map_err(|err| err.to_string())?;
    let lines: Vec<&str> = source.lines().collect();
    let mut collector = ExecutableTestSpanCollector { lines: &lines, ranges: Vec::new() };
    collector.visit_file(&file);
    Ok(collector.ranges)
}

/// Extract `@[A-Z]+-[0-9]+` scenario tags from a line, ignoring email-like or
/// identifier-embedded occurrences.
fn extract_scenario_tags(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut tags = Vec::new();
    let mut i = 0;

    while i < len {
        if bytes[i] != b'@' {
            i += 1;
            continue;
        }
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !prev_ok {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let prefix_start = j;
        while j < len && bytes[j].is_ascii_uppercase() {
            j += 1;
        }
        if j == prefix_start || j >= len || bytes[j] != b'-' {
            i += 1;
            continue;
        }
        j += 1;
        let digits_start = j;
        while j < len && bytes[j].is_ascii_digit() {
            j += 1;
        }
        let next_ok =
            j == len || !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-');
        if j > digits_start && next_ok {
            tags.push(line[i..j].to_owned());
            i = j;
        } else {
            i += 1;
        }
    }

    tags
}

/// Gherkin step keywords audited for Rust symbol and test-double leakage.
const GHERKIN_STEP_KEYWORDS: &[&str] = &["Given", "When", "Then", "And", "But"];

/// Forbidden test-double identifier prefixes in Gherkin step lines.
const FORBIDDEN_GHERKIN_TEST_DOUBLE_PREFIXES: &[&str] =
    &["Fake", "InMemory", "Scripted", "Deterministic"];

/// Enforce contract-level Gherkin steps across `spec/features/*.feature` by
/// rejecting Rust `Type::path` separators (`::`) and test-double prefixes
/// (`Fake`, `InMemory`, `Scripted`, `Deterministic`) on step lines
/// (`Given`, `When`, `Then`, `And`, `But`).
pub(crate) fn check_gherkin_no_implementation_leakage(repo_root: &Path) -> Result<(), String> {
    let features_dir = repo_root.join("spec/features");
    let mut feature_files = Vec::new();
    collect_files(&features_dir, &mut feature_files)?;
    feature_files.sort();

    for file in feature_files {
        if file.extension().and_then(|e| e.to_str()) != Some("feature") {
            continue;
        }
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        for (line_idx, line) in content.lines().enumerate() {
            let Some(step_text) = extract_gherkin_step_text(line) else {
                continue;
            };
            if let Some(violation) = find_gherkin_implementation_leakage_in_step(step_text) {
                return Err(format!(
                    "Gherkin implementation leakage ({violation}) found in `{}:{}`",
                    file.display(),
                    line_idx + 1,
                ));
            }
        }
    }

    Ok(())
}

/// Return the step body after a Gherkin step keyword (`Given`, `When`, `Then`,
/// `And`, or `But` followed by horizontal whitespace), or `None` for non-step
/// lines.
fn extract_gherkin_step_text(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    for keyword in GHERKIN_STEP_KEYWORDS {
        if let Some(rest) = trimmed.strip_prefix(keyword)
            && rest.as_bytes().first().is_some_and(|b| matches!(b, b' ' | b'\t'))
        {
            return Some(rest.trim_start());
        }
    }
    None
}

/// Detect Rust path separators (`::`) or forbidden test-double prefixes in one
/// Gherkin step line.
fn find_gherkin_implementation_leakage_in_step(step_text: &str) -> Option<String> {
    if step_text.contains("::") {
        return Some("Rust path separator `::`".to_owned());
    }

    let bytes = step_text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        if !is_ident_start(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let token = &step_text[start..i];
        for prefix in FORBIDDEN_GHERKIN_TEST_DOUBLE_PREFIXES {
            if token.starts_with(prefix) {
                return Some(format!(
                    "test-double identifier `{token}` with forbidden prefix `{prefix}`"
                ));
            }
        }
    }

    None
}

const VERIN_PACKAGES: &[&str] = &["verin", "verin-core", "verin-macros", "verin-macros-impl"];
const VERIN_GIT_URL: &str = "https://github.com/dkubb/verin.git";
const VERIN_GIT_URL_CANONICAL_BASE: &str = "https://github.com/dkubb/verin";
const FORBIDDEN_MANIFEST_VERIN_PATH_MARKERS: &[&str] = &[".tools/verin-pin", "symbiote-2026-dec"];
const DEP_SECTIONS: &[&str] = &["dependencies", "dev-dependencies", "build-dependencies"];

fn is_verin_package_name(name: &str) -> bool {
    VERIN_PACKAGES.contains(&name)
}

fn is_verin_git_url(url: &str) -> bool {
    let without_git_plus = url.strip_prefix("git+").unwrap_or(url);
    let base = without_git_plus.split(['?', '#']).next().unwrap_or(without_git_plus);
    let trimmed = base.trim_end_matches('/');
    let stripped = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let normalized = stripped.to_ascii_lowercase();
    normalized == VERIN_GIT_URL_CANONICAL_BASE
        || normalized == "ssh://git@github.com/dkubb/verin"
        || normalized == "git@github.com:dkubb/verin"
}

fn normalize_relative_path(raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn glob_segment_matches(pattern: &str, candidate: &str) -> bool {
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let candidate_chars: Vec<char> = candidate.chars().collect();
    let (mut pat_idx, mut cand_idx) = (0usize, 0usize);
    let mut wildcard_pat: Option<usize> = None;
    let mut wildcard_cand = 0usize;
    while cand_idx < candidate_chars.len() {
        if pat_idx < pattern_chars.len()
            && (pattern_chars[pat_idx] == '?'
                || pattern_chars[pat_idx] == candidate_chars[cand_idx])
        {
            pat_idx += 1;
            cand_idx += 1;
        } else if pat_idx < pattern_chars.len() && pattern_chars[pat_idx] == '*' {
            wildcard_pat = Some(pat_idx);
            pat_idx += 1;
            wildcard_cand = cand_idx;
        } else if let Some(saved_pat) = wildcard_pat {
            pat_idx = saved_pat + 1;
            wildcard_cand += 1;
            cand_idx = wildcard_cand;
        } else {
            return false;
        }
    }
    while pat_idx < pattern_chars.len() && pattern_chars[pat_idx] == '*' {
        pat_idx += 1;
    }
    pat_idx == pattern_chars.len()
}

fn glob_path_matches(pattern: &str, rel_path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|seg| !seg.is_empty()).collect();
    let txt_segs: Vec<&str> = rel_path.split('/').filter(|seg| !seg.is_empty()).collect();
    let mut dp = vec![vec![false; txt_segs.len() + 1]; pat_segs.len() + 1];
    dp[0][0] = true;
    for pi in 0..pat_segs.len() {
        if pat_segs[pi] == "**" {
            dp[pi + 1][0] = dp[pi][0];
        }
    }
    for pi in 0..pat_segs.len() {
        for ti in 0..txt_segs.len() {
            if pat_segs[pi] == "**" {
                dp[pi + 1][ti + 1] = dp[pi][ti + 1] || dp[pi + 1][ti];
            } else if glob_segment_matches(pat_segs[pi], txt_segs[ti]) {
                dp[pi + 1][ti + 1] = dp[pi][ti];
            }
        }
    }
    dp[pat_segs.len()][txt_segs.len()]
}

fn is_workspace_excluded(rel_dir: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|pattern| {
        if pattern.contains('*') || pattern.contains('?') {
            glob_path_matches(pattern, rel_dir)
        } else {
            rel_dir == pattern || rel_dir.starts_with(&format!("{pattern}/"))
        }
    })
}

fn expand_member_glob_segments(
    repo_root: &Path,
    cur_rel: &str,
    segments: &[&str],
    out_dirs: &mut BTreeSet<String>,
) -> Result<(), String> {
    let Some((&first, rest)) = segments.split_first() else {
        out_dirs.insert(cur_rel.to_owned());
        return Ok(());
    };
    let cur_dir =
        if cur_rel.is_empty() { repo_root.to_path_buf() } else { repo_root.join(cur_rel) };
    if !cur_dir.is_dir() {
        return Ok(());
    }
    if first == "**" {
        expand_member_glob_segments(repo_root, cur_rel, rest, out_dirs)?;
        let entries = fs::read_dir(&cur_dir)
            .map_err(|err| format!("failed to read `{}`: {err}", cur_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read workspace entry: {err}"))?;
            if !entry.path().is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if matches!(name.as_str(), ".git" | "target" | ".tools" | "mutants.out") {
                continue;
            }
            let next_rel = if cur_rel.is_empty() { name } else { format!("{cur_rel}/{name}") };
            expand_member_glob_segments(repo_root, &next_rel, segments, out_dirs)?;
        }
        return Ok(());
    }
    if first.contains('*') || first.contains('?') {
        let entries = fs::read_dir(&cur_dir)
            .map_err(|err| format!("failed to read `{}`: {err}", cur_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read workspace entry: {err}"))?;
            if !entry.path().is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if matches!(name.as_str(), ".git" | "target" | ".tools" | "mutants.out") {
                continue;
            }
            if glob_segment_matches(first, &name) {
                let next_rel = if cur_rel.is_empty() { name } else { format!("{cur_rel}/{name}") };
                expand_member_glob_segments(repo_root, &next_rel, rest, out_dirs)?;
            }
        }
        return Ok(());
    }
    let next_rel = if cur_rel.is_empty() { first.to_owned() } else { format!("{cur_rel}/{first}") };
    expand_member_glob_segments(repo_root, &next_rel, rest, out_dirs)
}

fn collect_in_tree_dep_paths(
    table: &toml::Table,
    manifest_rel_dir: &str,
    workspace_deps: Option<&toml::Table>,
    out_rel_dirs: &mut Vec<String>,
) {
    for section in DEP_SECTIONS {
        let Some(deps) = table.get(*section).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, dep_val) in deps {
            let Some(spec) = dep_val.as_table() else {
                continue;
            };
            if let Some(raw_path) = spec.get("path").and_then(toml::Value::as_str) {
                let combined = if manifest_rel_dir.is_empty() {
                    raw_path.to_owned()
                } else {
                    format!("{manifest_rel_dir}/{raw_path}")
                };
                if let Some(norm) = normalize_relative_path(&combined) {
                    out_rel_dirs.push(norm);
                }
            } else if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
                && let Some(ws_path) = workspace_deps
                    .and_then(|deps| deps.get(dep_key))
                    .and_then(toml::Value::as_table)
                    .and_then(|ws_spec| ws_spec.get("path"))
                    .and_then(toml::Value::as_str)
                && let Some(norm) = normalize_relative_path(ws_path)
            {
                out_rel_dirs.push(norm);
            }
        }
    }
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                collect_in_tree_dep_paths(
                    target_tbl,
                    manifest_rel_dir,
                    workspace_deps,
                    out_rel_dirs,
                );
            }
        }
    }
}

fn manifest_path_for_rel_dir(repo_root: &Path, rel_dir: &str) -> PathBuf {
    if rel_dir.is_empty() {
        repo_root.join("Cargo.toml")
    } else {
        repo_root.join(rel_dir).join("Cargo.toml")
    }
}

fn expand_in_tree_path_members(
    repo_root: &Path,
    workspace_deps: Option<&toml::Table>,
    excludes: &[String],
    member_rel_dirs: &mut BTreeSet<String>,
) {
    // Cargo automatically includes eligible in-tree path dependencies of
    // workspace members unless excluded or belonging to a nested workspace.
    let mut queue: VecDeque<String> = member_rel_dirs.iter().cloned().collect();
    while let Some(rel_dir) = queue.pop_front() {
        let manifest_path = manifest_path_for_rel_dir(repo_root, &rel_dir);
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(table) = toml::from_str::<toml::Table>(&raw) else {
            continue;
        };
        let mut dep_rel_dirs = Vec::new();
        collect_in_tree_dep_paths(&table, &rel_dir, workspace_deps, &mut dep_rel_dirs);
        for dep_dir in dep_rel_dirs {
            if dep_dir.is_empty()
                || member_rel_dirs.contains(&dep_dir)
                || is_workspace_excluded(&dep_dir, excludes)
            {
                continue;
            }
            let dep_manifest = repo_root.join(&dep_dir).join("Cargo.toml");
            if !dep_manifest.is_file() {
                continue;
            }
            let is_nested_workspace = fs::read_to_string(&dep_manifest)
                .ok()
                .and_then(|dep_raw| toml::from_str::<toml::Table>(&dep_raw).ok())
                .is_some_and(|dep_tbl| dep_tbl.contains_key("workspace"));
            if is_nested_workspace {
                continue;
            }
            member_rel_dirs.insert(dep_dir.clone());
            queue.push_back(dep_dir);
        }
    }
}

/// Discover workspace member manifests authoritatively from root `Cargo.toml`'s
/// `[workspace].members` (handling glob patterns and explicit paths), respecting
/// `[workspace].exclude`, and following eligible in-tree path dependencies that
/// Cargo automatically includes in the workspace.
fn discover_workspace_member_manifests(
    repo_root: &Path,
    root_table: &toml::Table,
) -> Result<Vec<PathBuf>, String> {
    let root_path = repo_root.join("Cargo.toml");
    let Some(workspace) = root_table.get("workspace").and_then(toml::Value::as_table) else {
        return Err(format!("`{}` must define `[workspace]`", root_path.display()));
    };
    let Some(members_arr) = workspace.get("members").and_then(toml::Value::as_array) else {
        return Err(format!("`{}` must define `[workspace].members`", root_path.display()));
    };
    let mut member_patterns = Vec::with_capacity(members_arr.len());
    for entry in members_arr {
        let Some(pat) = entry.as_str().filter(|s| !s.is_empty()) else {
            return Err(format!(
                "`{}` `[workspace].members` entries must be non-empty strings",
                root_path.display(),
            ));
        };
        member_patterns.push(pat);
    }

    let excludes: Vec<String> =
        workspace.get("exclude").and_then(toml::Value::as_array).map_or_default(|arr| {
            arr.iter()
                .filter_map(toml::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|pat| pat.replace('\\', "/").trim_matches('/').to_owned())
                .collect()
        });

    let mut member_rel_dirs: BTreeSet<String> = BTreeSet::new();
    for pattern in member_patterns {
        let normalized_pat = pattern.replace('\\', "/");
        if normalized_pat.contains('*') || normalized_pat.contains('?') {
            let segments: Vec<&str> =
                normalized_pat.split('/').filter(|seg| !seg.is_empty() && *seg != ".").collect();
            let mut matched = BTreeSet::new();
            expand_member_glob_segments(repo_root, "", &segments, &mut matched)?;
            for rel_dir in matched {
                if !is_workspace_excluded(&rel_dir, &excludes)
                    && manifest_path_for_rel_dir(repo_root, &rel_dir).is_file()
                {
                    member_rel_dirs.insert(rel_dir);
                }
            }
        } else {
            let Some(rel_dir) = normalize_relative_path(&normalized_pat) else {
                return Err(format!(
                    "`{}` `[workspace].members` pattern `{pattern}` escapes workspace root",
                    root_path.display(),
                ));
            };
            if is_workspace_excluded(&rel_dir, &excludes) {
                continue;
            }
            let manifest = manifest_path_for_rel_dir(repo_root, &rel_dir);
            if !manifest.is_file() {
                return Err(format!(
                    "`{}` `[workspace].members` entry `{pattern}` is missing `{}`",
                    root_path.display(),
                    manifest.display(),
                ));
            }
            member_rel_dirs.insert(rel_dir);
        }
    }

    let workspace_deps = workspace.get("dependencies").and_then(toml::Value::as_table);
    expand_in_tree_path_members(repo_root, workspace_deps, &excludes, &mut member_rel_dirs);

    Ok(member_rel_dirs
        .into_iter()
        .map(|rel_dir| manifest_path_for_rel_dir(repo_root, &rel_dir))
        .collect())
}

/// Enforce portable `verin` GitHub pin parity across root `Cargo.toml`,
/// `xtask/Cargo.toml`, workspace crate manifests, both lockfiles,
/// `docs/verification.md`, and `docs/verin-feature-requests.md`.
pub(crate) fn check_verin_pin_parity(repo_root: &Path) -> Result<(), String> {
    let root_path = repo_root.join("Cargo.toml");
    let root_raw = fs::read_to_string(&root_path)
        .map_err(|err| format!("failed to read `{}`: {err}", root_path.display()))?;
    check_manifest_no_legacy_verin_paths(&root_path, &root_raw)?;
    let root_table: toml::Table = toml::from_str(&root_raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", root_path.display()))?;
    check_no_verin_source_overrides(&root_table, &root_path)?;
    let root_rev = extract_root_verin_pin(&root_table, &root_path)?;

    let xtask_path = repo_root.join("xtask/Cargo.toml");
    let xtask_raw = fs::read_to_string(&xtask_path)
        .map_err(|err| format!("failed to read `{}`: {err}", xtask_path.display()))?;
    check_manifest_no_legacy_verin_paths(&xtask_path, &xtask_raw)?;
    let xtask_table: toml::Table = toml::from_str(&xtask_raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", xtask_path.display()))?;
    check_no_verin_source_overrides(&xtask_table, &xtask_path)?;
    check_xtask_verin_pin(&xtask_table, &xtask_path, &root_rev)?;

    let member_manifests = discover_workspace_member_manifests(repo_root, &root_table)?;

    for manifest_path in member_manifests {
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        check_manifest_no_legacy_verin_paths(&manifest_path, &raw)?;
        let table: toml::Table = toml::from_str(&raw)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        check_no_verin_source_overrides(&table, &manifest_path)?;
        check_member_verin_inheritance(&table, &manifest_path)?;
    }

    for lock_rel in ["Cargo.lock", "xtask/Cargo.lock"] {
        let lock_path = repo_root.join(lock_rel);
        let lock_raw = fs::read_to_string(&lock_path)
            .map_err(|err| format!("failed to read `{}`: {err}", lock_path.display()))?;
        check_lockfile_verin_pin(&lock_path, &lock_raw, &root_rev)?;
    }

    for doc_rel in ["docs/verification.md", "docs/verin-feature-requests.md"] {
        let docs_path = repo_root.join(doc_rel);
        let docs_md = fs::read_to_string(&docs_path)
            .map_err(|err| format!("failed to read `{}`: {err}", docs_path.display()))?;
        check_verification_doc_verin_pin(&docs_path, &docs_md, &root_rev)?;
    }

    Ok(())
}

fn is_full_lowercase_git_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn check_manifest_no_legacy_verin_paths(manifest_path: &Path, raw: &str) -> Result<(), String> {
    let normalized = raw.replace('\\', "/");
    for marker in FORBIDDEN_MANIFEST_VERIN_PATH_MARKERS {
        if normalized.contains(marker) {
            return Err(format!(
                "manifest `{}` references forbidden legacy path marker `{marker}`",
                manifest_path.display(),
            ));
        }
    }
    Ok(())
}

fn check_no_verin_source_overrides(table: &toml::Table, path: &Path) -> Result<(), String> {
    if let Some(patch_root) = table.get("patch").and_then(toml::Value::as_table) {
        for (source_key, patch_val) in patch_root {
            if is_verin_git_url(source_key) {
                return Err(format!(
                    "`{}` forbids `[patch.\"{source_key}\"]` override targeting `verin`",
                    path.display(),
                ));
            }
            if let Some(patch_entries) = patch_val.as_table() {
                for (dep_key, dep_val) in patch_entries {
                    if is_verin_dependency(dep_key, dep_val) {
                        return Err(format!(
                            "`{}` forbids `[patch.\"{source_key}\"].{dep_key}` override targeting `verin`",
                            path.display(),
                        ));
                    }
                }
            }
        }
    }
    if let Some(replace_tbl) = table.get("replace").and_then(toml::Value::as_table) {
        for (spec_key, dep_val) in replace_tbl {
            let targets_verin = if let Some((url, pkg_ver)) = spec_key.split_once('#') {
                let pkg = pkg_ver.split(':').next().unwrap_or(pkg_ver);
                is_verin_git_url(url) || is_verin_package_name(pkg)
            } else {
                let pkg = spec_key.split(':').next().unwrap_or(spec_key);
                is_verin_package_name(pkg)
            };
            if targets_verin || is_verin_dependency(spec_key, dep_val) {
                return Err(format!(
                    "`{}` forbids `[replace]` override `{spec_key}` targeting `verin`",
                    path.display(),
                ));
            }
        }
    }
    Ok(())
}

fn is_verin_dependency(dep_key: &str, dep_val: &toml::Value) -> bool {
    if is_verin_package_name(dep_key) {
        return true;
    }
    let Some(spec) = dep_val.as_table() else {
        return false;
    };
    spec.get("package").and_then(toml::Value::as_str).is_some_and(is_verin_package_name)
        || spec.get("git").and_then(toml::Value::as_str).is_some_and(is_verin_git_url)
}

fn validate_verin_git_pin_spec(spec: &toml::Value, label: &str) -> Result<String, String> {
    let Some(table) = spec.as_table() else {
        return Err(format!("{label} must be an inline or standard TOML table"));
    };
    if table.get("git").and_then(toml::Value::as_str) != Some(VERIN_GIT_URL) {
        return Err(format!("{label} must set `git = \"{VERIN_GIT_URL}\"`"));
    }
    let Some(rev) = table.get("rev").and_then(toml::Value::as_str) else {
        return Err(format!("{label} must pin an immutable 40-char `rev`"));
    };
    if !is_full_lowercase_git_sha(rev) {
        return Err(format!("{label} `rev = \"{rev}\"` must be a 40-char lowercase git SHA"));
    }
    for forbidden in ["path", "branch", "tag", "version", "workspace"] {
        if table.contains_key(forbidden) {
            return Err(format!("{label} must not set `{forbidden}` alongside a git `rev` pin"));
        }
    }
    if table.get("default-features").and_then(toml::Value::as_bool) != Some(false) {
        return Err(format!("{label} must set `default-features = false`"));
    }
    Ok(rev.to_owned())
}

fn extract_root_verin_pin(root: &toml::Table, path: &Path) -> Result<String, String> {
    let Some(ws_deps) = root
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|ws| ws.get("dependencies"))
        .and_then(toml::Value::as_table)
    else {
        return Err(format!("`{}` must define `[workspace.dependencies]`", path.display()));
    };
    let Some(verin_spec) = ws_deps.get("verin") else {
        return Err(format!("`{}` must define `[workspace.dependencies].verin`", path.display()));
    };
    let rev = validate_verin_git_pin_spec(
        verin_spec,
        &format!("`{}` `[workspace.dependencies].verin`", path.display()),
    )?;
    for (dep_key, dep_val) in ws_deps {
        if dep_key != "verin" && is_verin_dependency(dep_key, dep_val) {
            return Err(format!(
                "`{}` defines duplicate `verin` workspace dependency `{dep_key}`",
                path.display(),
            ));
        }
    }
    check_no_extra_verin_dep_tables(root, path, false)?;
    if let Some(targets) = root.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                check_no_extra_verin_dep_tables(target_tbl, path, false)?;
            }
        }
    }
    Ok(rev)
}

fn check_xtask_verin_pin(
    xtask: &toml::Table,
    path: &Path,
    expected_rev: &str,
) -> Result<(), String> {
    let Some(deps) = xtask.get("dependencies").and_then(toml::Value::as_table) else {
        return Err(format!("`{}` must define `[dependencies]`", path.display()));
    };
    let Some(verin_spec) = deps.get("verin") else {
        return Err(format!("`{}` must define `[dependencies].verin`", path.display()));
    };
    let rev = validate_verin_git_pin_spec(
        verin_spec,
        &format!("`{}` `[dependencies].verin`", path.display()),
    )?;
    if rev != expected_rev {
        return Err(format!(
            "`{}` pins `verin` rev `{rev}` but root `Cargo.toml` pins `{expected_rev}`",
            path.display(),
        ));
    }
    check_no_extra_verin_dep_tables(xtask, path, true)?;
    if let Some(targets) = xtask.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                check_no_extra_verin_dep_tables(target_tbl, path, false)?;
            }
        }
    }
    Ok(())
}

fn check_no_extra_verin_dep_tables(
    table: &toml::Table,
    path: &Path,
    allow_top_level_dependencies_verin: bool,
) -> Result<(), String> {
    for section in DEP_SECTIONS {
        let Some(deps) = table.get(*section).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, dep_val) in deps {
            if allow_top_level_dependencies_verin
                && *section == "dependencies"
                && dep_key == "verin"
            {
                continue;
            }
            if is_verin_dependency(dep_key, dep_val) {
                return Err(format!(
                    "`{}` defines duplicate `verin` dependency `{dep_key}` in `[{section}]`",
                    path.display(),
                ));
            }
        }
    }
    Ok(())
}

fn check_member_verin_inheritance(member: &toml::Table, path: &Path) -> Result<(), String> {
    check_member_verin_dep_tables(member, path)?;
    if let Some(targets) = member.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                check_member_verin_dep_tables(target_tbl, path)?;
            }
        }
    }
    Ok(())
}

fn check_member_verin_dep_tables(table: &toml::Table, path: &Path) -> Result<(), String> {
    for section in DEP_SECTIONS {
        let Some(deps) = table.get(*section).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, dep_val) in deps {
            if !is_verin_dependency(dep_key, dep_val) {
                continue;
            }
            if dep_key != "verin" {
                return Err(format!(
                    "`{}` `[{section}].{dep_key}` must inherit `verin = {{ workspace = true }}` directly",
                    path.display(),
                ));
            }
            let Some(spec) = dep_val.as_table() else {
                return Err(format!(
                    "`{}` `[{section}].verin` must use `{{ workspace = true }}`",
                    path.display(),
                ));
            };
            if spec.get("workspace").and_then(toml::Value::as_bool) != Some(true) {
                return Err(format!(
                    "`{}` `[{section}].verin` must set `workspace = true`",
                    path.display(),
                ));
            }
            for forbidden in ["path", "git", "rev", "branch", "tag", "version", "package"] {
                if spec.contains_key(forbidden) {
                    return Err(format!(
                        "`{}` `[{section}].verin` must not duplicate `{forbidden}` inline",
                        path.display(),
                    ));
                }
            }
            if spec.get("default-features").and_then(toml::Value::as_bool) == Some(true) {
                return Err(format!(
                    "`{}` `[{section}].verin` must not re-enable `default-features = true`",
                    path.display(),
                ));
            }
        }
    }
    Ok(())
}

fn contains_hex_bounded_token(text: &str, token: &str) -> bool {
    let bytes = text.as_bytes();
    for (idx, _) in text.match_indices(token) {
        let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let next_idx = idx + token.len();
        let next_ok = next_idx == bytes.len() || !bytes[next_idx].is_ascii_alphanumeric();
        if prev_ok && next_ok {
            return true;
        }
    }
    false
}

fn check_lockfile_verin_pin(
    lock_path: &Path,
    lock_raw: &str,
    expected_rev: &str,
) -> Result<(), String> {
    let lock_table: toml::Table = toml::from_str(lock_raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", lock_path.display()))?;
    let Some(packages) = lock_table.get("package").and_then(toml::Value::as_array) else {
        return Err(format!("lockfile `{}` is missing `[[package]]` entries", lock_path.display()));
    };
    let expected_source = format!("git+{VERIN_GIT_URL}?rev={expected_rev}#{expected_rev}");
    let mut found_verin = false;
    for pkg_val in packages {
        let Some(pkg) = pkg_val.as_table() else {
            continue;
        };
        let name = pkg.get("name").and_then(toml::Value::as_str);
        let source = pkg.get("source").and_then(toml::Value::as_str);
        let is_verin_entry =
            name.is_some_and(is_verin_package_name) || source.is_some_and(is_verin_git_url);
        if !is_verin_entry {
            continue;
        }
        if name == Some("verin") {
            found_verin = true;
        }
        if source != Some(expected_source.as_str()) {
            let pkg_label = name.unwrap_or("<unnamed>");
            let actual = source.unwrap_or("<local path / missing source>");
            return Err(format!(
                "lockfile `{}` resolves `{pkg_label}` from `{actual}` instead of `{expected_source}`",
                lock_path.display(),
            ));
        }
    }
    if !found_verin {
        return Err(format!(
            "lockfile `{}` does not contain a resolved `verin` package entry",
            lock_path.display(),
        ));
    }
    Ok(())
}

fn check_verification_doc_verin_pin(
    docs_path: &Path,
    docs_md: &str,
    expected_rev: &str,
) -> Result<(), String> {
    let normalized = docs_md.replace('\\', "/");
    if normalized.contains(".tools/verin-pin") {
        return Err(format!(
            "`{}` still references legacy `.tools/verin-pin`",
            docs_path.display()
        ));
    }
    if !docs_md.contains(VERIN_GIT_URL) {
        return Err(format!("`{}` must reference `{VERIN_GIT_URL}`", docs_path.display()));
    }
    if !contains_hex_bounded_token(docs_md, expected_rev) {
        return Err(format!(
            "`{}` does not reference exact pinned `verin` rev `{expected_rev}`",
            docs_path.display(),
        ));
    }
    Ok(())
}

/// Classification of a `pub trait` declared in `crates/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublicTraitKind {
    /// Injectable I/O or runtime boundary that must have a simulator `impl` in
    /// `crates/symbiote-sim/src/`.
    Port,
    /// Pure value or domain abstraction that does not require a simulator port `impl`.
    DomainTrait,
}

/// Closed-manifest entry classifying one `pub trait` declared under `crates/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PublicTraitManifestEntry {
    crate_name: &'static str,
    trait_name: &'static str,
    kind: PublicTraitKind,
}

/// Canonical closed manifest of every `pub trait` declared across `crates/`.
///
/// Any new `pub trait` must be classified here as either [`PublicTraitKind::Port`]
/// (requiring a deterministic simulator implementation in `crates/symbiote-sim/src/`)
/// or [`PublicTraitKind::DomainTrait`], and any removed trait fails verification
/// until pruned.
const PUBLIC_TRAIT_MANIFEST: &[PublicTraitManifestEntry] = &[
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "CgroupV2Fs",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "ManagedChildPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "ProcessControlPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "ProcessRunner",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "ProcessSpawner",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "SpawnedProcess",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-llm",
        trait_name: "HttpTransport",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-llm",
        trait_name: "HttpTransportSpawner",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-llm",
        trait_name: "SpawnedHttpRequest",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-atlas",
        trait_name: "PatternCatalog",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-context",
        trait_name: "ContextItemBytes",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-event-log",
        trait_name: "CausalRecord",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-petri",
        trait_name: "GuardedToken",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ArtifactStore",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ClockPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ContextStoreSink",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "EventLogStore",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "RuntimeEnv",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "WorkerPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-scheduler",
        trait_name: "Ranker",
        kind: PublicTraitKind::Port,
    },
];

/// Enforce closed `pub trait` classification across `crates/` and verify every
/// declared [`PublicTraitKind::Port`] has a non-test `impl` in `crates/symbiote-sim/src/`.
pub(crate) fn check_port_parity(repo_root: &Path) -> Result<(), String> {
    check_port_parity_with(repo_root, PUBLIC_TRAIT_MANIFEST)
}

fn check_port_parity_with(
    repo_root: &Path,
    manifest: &[PublicTraitManifestEntry],
) -> Result<(), String> {
    let mut manifest_map: BTreeMap<(&str, &str), PublicTraitKind> = BTreeMap::new();
    for entry in manifest {
        if manifest_map.insert((entry.crate_name, entry.trait_name), entry.kind).is_some() {
            return Err(format!(
                "duplicate `PUBLIC_TRAIT_MANIFEST` entry `{}::{}`",
                entry.crate_name, entry.trait_name
            ));
        }
    }

    let crates_dir = repo_root.join("crates");
    let packages = discover_package_dirs(&crates_dir)?;
    let mut discovered_traits: BTreeMap<(String, String), DiscoveredPubTrait> = BTreeMap::new();
    let mut crate_reexports: BTreeMap<String, CrateExportGraph> = BTreeMap::new();
    for (pkg_name, pkg_dir) in &packages {
        let mut crate_traits = Vec::new();
        let mut reexports = CrateExportGraph::default();
        collect_crate_pub_traits(pkg_dir, &mut crate_traits, &mut reexports)?;
        crate_reexports.insert(pkg_name.clone(), reexports);
        for trait_info in crate_traits {
            let key = (pkg_name.clone(), trait_info.trait_name.clone());
            if let Some(existing) = discovered_traits.get(&key) {
                if existing.canonical_file == trait_info.canonical_file
                    && existing.line == trait_info.line
                    && existing.mod_path == trait_info.mod_path
                {
                    continue;
                }
                let first_mod = format_mod_path(pkg_name, &existing.mod_path);
                let second_mod = format_mod_path(pkg_name, &trait_info.mod_path);
                return Err(format!(
                    "ambiguous duplicate `pub trait {}` in `{pkg_name}`: declared at `{}:{}` (module `{first_mod}`) and `{}:{}` (module `{second_mod}`)",
                    trait_info.trait_name,
                    existing.file.display(),
                    existing.line,
                    trait_info.file.display(),
                    trait_info.line,
                ));
            }
            discovered_traits.insert(key, trait_info);
        }
    }

    for ((crate_name, trait_name), trait_info) in &discovered_traits {
        if !manifest_map.contains_key(&(crate_name.as_str(), trait_name.as_str())) {
            return Err(format!(
                "unclassified `pub trait {trait_name}` in `{crate_name}` (`{}:{}`): classify it as `Port` or `DomainTrait` in `PUBLIC_TRAIT_MANIFEST`",
                trait_info.file.display(),
                trait_info.line,
            ));
        }
    }

    for entry in manifest {
        if !discovered_traits
            .contains_key(&(entry.crate_name.to_owned(), entry.trait_name.to_owned()))
        {
            return Err(format!(
                "stale `PUBLIC_TRAIT_MANIFEST` entry `{}::{}` no longer exists under `crates/`",
                entry.crate_name, entry.trait_name
            ));
        }
    }

    let expected_ports: BTreeMap<(String, String), (&str, &str)> = manifest
        .iter()
        .filter(|entry| entry.kind == PublicTraitKind::Port)
        .map(|entry| {
            (
                (entry.crate_name.replace('-', "_"), entry.trait_name.to_owned()),
                (entry.crate_name, entry.trait_name),
            )
        })
        .collect();

    if expected_ports.is_empty() {
        return Ok(());
    }

    let expected_port_paths =
        build_expected_port_paths(&expected_ports, &discovered_traits, &crate_reexports);

    let sim_dir = repo_root.join("crates/symbiote-sim");
    if !sim_dir.join("src").is_dir() {
        return Err(format!(
            "missing simulator crate source directory `{}`",
            sim_dir.join("src").display()
        ));
    }
    let implemented_ports = collect_sim_implemented_ports(&sim_dir, &expected_port_paths)?;
    let mut missing: Vec<String> = Vec::new();
    for (key, (crate_name, trait_name)) in &expected_ports {
        if !implemented_ports.contains(key) {
            missing.push(format!("{crate_name}::{trait_name}"));
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "port-parity violation: `crates/symbiote-sim/src/` lacks simulator `impl` for port(s): {}",
            missing.join(", ")
        ));
    }

    Ok(())
}

fn build_expected_port_paths(
    expected_ports: &BTreeMap<(String, String), (&str, &str)>,
    discovered_traits: &BTreeMap<(String, String), DiscoveredPubTrait>,
    crate_reexports: &BTreeMap<String, CrateExportGraph>,
) -> BTreeMap<Vec<String>, (String, String)> {
    let mut expected_port_paths: BTreeMap<Vec<String>, (String, String)> = BTreeMap::new();
    for (key, &(crate_name, trait_name)) in expected_ports {
        let Some(trait_info) =
            discovered_traits.get(&(crate_name.to_owned(), trait_name.to_owned()))
        else {
            continue;
        };
        let crate_ident = &key.0;
        let mut defining_path = Vec::with_capacity(2 + trait_info.mod_path.len());
        defining_path.push(crate_ident.clone());
        defining_path.extend(trait_info.mod_path.iter().cloned());
        defining_path.push(trait_name.to_owned());
        expected_port_paths.insert(defining_path, key.clone());

        if let Some(reexports) = crate_reexports.get(crate_name) {
            let mut rel_target = trait_info.mod_path.clone();
            rel_target.push(trait_name.to_owned());
            for exported_path in reexports.public_export_paths_for(crate_ident, &rel_target) {
                expected_port_paths.insert(exported_path, key.clone());
            }
        }
    }
    expected_port_paths
}

fn discover_package_dirs(root_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    if !root_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    let entries = fs::read_dir(root_dir)
        .map_err(|err| format!("failed to read `{}`: {err}", root_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read directory entry: {err}"))?;
        let pkg_dir = entry.path();
        let manifest_path = pkg_dir.join("Cargo.toml");
        if !pkg_dir.is_dir() || !manifest_path.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let table: toml::Table = toml::from_str(&raw)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        let pkg_name = table
            .get("package")
            .and_then(toml::Value::as_table)
            .and_then(|pkg| pkg.get("name"))
            .and_then(toml::Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("missing `[package] name` in `{}`", manifest_path.display()))?;
        dirs.push((pkg_name, pkg_dir));
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(dirs)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum CfgExpr {
    True,
    False,
    Atom(String),
    Not(Box<Self>),
    All(Vec<Self>),
    Any(Vec<Self>),
}

impl CfgExpr {
    fn and(lhs: Self, rhs: Self) -> Self {
        Self::All(vec![lhs, rhs]).simplify()
    }

    fn or(lhs: Self, rhs: Self) -> Self {
        Self::Any(vec![lhs, rhs]).simplify()
    }

    fn negate(self) -> Self {
        Self::Not(Box::new(self)).simplify()
    }

    fn simplify(self) -> Self {
        match self {
            Self::True | Self::False | Self::Atom(_) => self,
            Self::Not(inner) => match inner.simplify() {
                Self::True => Self::False,
                Self::False => Self::True,
                Self::Not(double_inner) => *double_inner,
                other => Self::Not(Box::new(other)),
            },
            Self::All(items) => {
                let mut flat = Vec::new();
                for item in items {
                    match item.simplify() {
                        Self::False => return Self::False,
                        Self::True => {}
                        Self::All(nested) => flat.extend(nested),
                        other => flat.push(other),
                    }
                }
                flat.sort();
                flat.dedup();
                for expr in &flat {
                    let negated = expr.clone().negate();
                    if flat.binary_search(&negated).is_ok() {
                        return Self::False;
                    }
                }
                match flat.len() {
                    0 => Self::True,
                    1 => flat.into_iter().next().unwrap_or(Self::True),
                    _ => Self::All(flat),
                }
            }
            Self::Any(items) => {
                let mut flat = Vec::new();
                for item in items {
                    match item.simplify() {
                        Self::True => return Self::True,
                        Self::False => {}
                        Self::Any(nested) => flat.extend(nested),
                        other => flat.push(other),
                    }
                }
                flat.sort();
                flat.dedup();
                for expr in &flat {
                    let negated = expr.clone().negate();
                    if flat.binary_search(&negated).is_ok() {
                        return Self::True;
                    }
                }
                match flat.len() {
                    0 => Self::False,
                    1 => flat.into_iter().next().unwrap_or(Self::False),
                    _ => Self::Any(flat),
                }
            }
        }
    }

    fn substitute(&self, atom: &str, value: bool) -> Self {
        match self {
            Self::True => Self::True,
            Self::False => Self::False,
            Self::Atom(name) if name == atom => {
                if value {
                    Self::True
                } else {
                    Self::False
                }
            }
            Self::Atom(name) => Self::Atom(name.clone()),
            Self::Not(inner) => inner.substitute(atom, value).negate(),
            Self::All(items) => {
                Self::All(items.iter().map(|i| i.substitute(atom, value)).collect()).simplify()
            }
            Self::Any(items) => {
                Self::Any(items.iter().map(|i| i.substitute(atom, value)).collect()).simplify()
            }
        }
    }

    fn first_unit_literal(&self) -> Option<(String, bool)> {
        match self {
            Self::Atom(name) => Some((name.clone(), true)),
            Self::Not(inner) => match inner.as_ref() {
                Self::Atom(name) => Some((name.clone(), false)),
                _ => None,
            },
            Self::All(items) => items.iter().find_map(|item| match item {
                Self::Atom(name) => Some((name.clone(), true)),
                Self::Not(inner) => match inner.as_ref() {
                    Self::Atom(name) => Some((name.clone(), false)),
                    _ => None,
                },
                _ => None,
            }),
            _ => None,
        }
    }

    fn first_atom(&self) -> Option<String> {
        match self {
            Self::True | Self::False => None,
            Self::Atom(name) => Some(name.clone()),
            Self::Not(inner) => inner.first_atom(),
            Self::All(items) | Self::Any(items) => items.iter().find_map(Self::first_atom),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Satisfiability {
    Sat,
    Unsat,
    Indeterminate,
}

impl CfgExpr {
    fn satisfiability(&self) -> Satisfiability {
        let mut budget = 256usize;
        Self::satisfiability_dpll(&self.clone().simplify(), &mut budget)
    }

    fn satisfiability_dpll(expr: &Self, budget: &mut usize) -> Satisfiability {
        match expr {
            Self::True => return Satisfiability::Sat,
            Self::False => return Satisfiability::Unsat,
            _ => {}
        }
        if let Some((atom, val)) = expr.first_unit_literal() {
            let next = expr.substitute(&atom, val);
            return Self::satisfiability_dpll(&next, budget);
        }
        let Some(atom) = expr.first_atom() else {
            return Satisfiability::Sat;
        };
        if *budget == 0 {
            return Satisfiability::Indeterminate;
        }
        *budget -= 1;
        match Self::satisfiability_dpll(&expr.substitute(&atom, true), budget) {
            Satisfiability::Sat => Satisfiability::Sat,
            Satisfiability::Unsat => {
                Self::satisfiability_dpll(&expr.substitute(&atom, false), budget)
            }
            Satisfiability::Indeterminate => {
                match Self::satisfiability_dpll(&expr.substitute(&atom, false), budget) {
                    Satisfiability::Sat => Satisfiability::Sat,
                    Satisfiability::Unsat | Satisfiability::Indeterminate => {
                        Satisfiability::Indeterminate
                    }
                }
            }
        }
    }

    fn is_definitely_satisfiable(&self) -> bool {
        self.satisfiability() == Satisfiability::Sat
    }

    fn is_possibly_satisfiable(&self) -> bool {
        self.satisfiability() != Satisfiability::Unsat
    }
}

fn parse_cfg_expr(input: syn::parse::ParseStream<'_>) -> syn::Result<CfgExpr> {
    if input.peek(syn::LitBool) {
        let lit: syn::LitBool = input.parse()?;
        return Ok(if lit.value { CfgExpr::True } else { CfgExpr::False });
    }
    let path: syn::Path = input.parse()?;
    let key =
        path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect::<Vec<_>>().join("::");
    if input.peek(syn::token::Paren) {
        let content;
        let _paren = syn::parenthesized!(content in input);
        if path.is_ident("all") {
            let items = content.parse_terminated(parse_cfg_expr, syn::Token![,])?;
            return Ok(CfgExpr::All(items.into_iter().collect()));
        }
        if path.is_ident("any") {
            let items = content.parse_terminated(parse_cfg_expr, syn::Token![,])?;
            return Ok(CfgExpr::Any(items.into_iter().collect()));
        }
        if path.is_ident("not") {
            let inner = parse_cfg_expr(&content)?;
            if content.peek(syn::Token![,]) {
                let _comma: syn::Token![,] = content.parse()?;
            }
            if !content.is_empty() {
                return Err(content.error("expected single predicate inside `not(...)`"));
            }
            return Ok(CfgExpr::Not(Box::new(inner)));
        }
        let raw: TokenStream = content.parse()?;
        return Ok(CfgExpr::Atom(format!("{key}({raw})")));
    }
    if input.peek(syn::Token![=]) {
        let _eq: syn::Token![=] = input.parse()?;
        if input.peek(syn::LitStr) {
            let lit: syn::LitStr = input.parse()?;
            return Ok(CfgExpr::Atom(format!("{key}={:?}", lit.value())));
        }
        let mut raw = Vec::new();
        while !input.is_empty() && !input.peek(syn::Token![,]) {
            let tt: TokenTree = input.parse()?;
            raw.push(tt);
        }
        let raw_stream: TokenStream = raw.into_iter().collect();
        return Ok(CfgExpr::Atom(format!("{key}={raw_stream}")));
    }
    if path.is_ident("test") {
        return Ok(CfgExpr::False);
    }
    Ok(CfgExpr::Atom(key))
}

fn parse_cfg_expr_tokens(tokens: TokenStream) -> Option<CfgExpr> {
    let parser = |input: syn::parse::ParseStream<'_>| -> syn::Result<CfgExpr> {
        let expr = parse_cfg_expr(input)?;
        if input.peek(syn::Token![,]) {
            let _comma: syn::Token![,] = input.parse()?;
        }
        if !input.is_empty() {
            return Err(input.error("unexpected trailing tokens in `cfg` predicate"));
        }
        Ok(expr)
    };
    syn::parse::Parser::parse2(parser, tokens).ok()
}

fn parse_cfg_attr_args(tokens: TokenStream) -> Option<(CfgExpr, Vec<syn::Meta>)> {
    let parser = |input: syn::parse::ParseStream<'_>| -> syn::Result<(CfgExpr, Vec<syn::Meta>)> {
        let pred = parse_cfg_expr(input)?;
        let mut metas = Vec::new();
        while input.peek(syn::Token![,]) {
            let _comma: syn::Token![,] = input.parse()?;
            if input.is_empty() {
                break;
            }
            metas.push(input.parse::<syn::Meta>()?);
        }
        if !input.is_empty() {
            return Err(input.error("unexpected trailing tokens in `cfg_attr`"));
        }
        Ok((pred, metas))
    };
    syn::parse::Parser::parse2(parser, tokens).ok()
}

fn extract_cfg_expr_from_meta(meta: &syn::Meta) -> CfgExpr {
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let syn::Meta::List(list) = meta else {
        return CfgExpr::True;
    };
    if matches!(seg_refs.as_slice(), ["cfg"] | ["core" | "std", "cfg"]) {
        return parse_cfg_expr_tokens(list.tokens.clone()).map_or(CfgExpr::True, CfgExpr::simplify);
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let Some((pred, metas)) = parse_cfg_attr_args(list.tokens.clone())
    {
        let nested =
            CfgExpr::All(metas.iter().map(extract_cfg_expr_from_meta).collect()).simplify();
        return CfgExpr::or(pred.negate(), nested);
    }
    CfgExpr::True
}

fn attrs_cfg_expr(attrs: &[syn::Attribute]) -> CfgExpr {
    CfgExpr::All(attrs.iter().map(|attr| extract_cfg_expr_from_meta(&attr.meta)).collect())
        .simplify()
}

fn conjoin_attrs_cfg(inherited: &CfgExpr, attrs: &[syn::Attribute]) -> Option<CfgExpr> {
    let combined = CfgExpr::and(inherited.clone(), attrs_cfg_expr(attrs));
    combined.is_possibly_satisfiable().then_some(combined)
}

fn conjoin_attrs_cfg_strict(inherited: &CfgExpr, attrs: &[syn::Attribute]) -> Option<CfgExpr> {
    let combined = CfgExpr::and(inherited.clone(), attrs_cfg_expr(attrs));
    combined.is_definitely_satisfiable().then_some(combined)
}

fn has_cfg_test_attr(attrs: &[syn::Attribute]) -> bool {
    conjoin_attrs_cfg(&CfgExpr::True, attrs).is_none()
}

fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(i) => &i.attrs,
        syn::Item::Enum(i) => &i.attrs,
        syn::Item::ExternCrate(i) => &i.attrs,
        syn::Item::Fn(i) => &i.attrs,
        syn::Item::ForeignMod(i) => &i.attrs,
        syn::Item::Impl(i) => &i.attrs,
        syn::Item::Macro(i) => &i.attrs,
        syn::Item::Mod(i) => &i.attrs,
        syn::Item::Static(i) => &i.attrs,
        syn::Item::Struct(i) => &i.attrs,
        syn::Item::Trait(i) => &i.attrs,
        syn::Item::TraitAlias(i) => &i.attrs,
        syn::Item::Type(i) => &i.attrs,
        syn::Item::Union(i) => &i.attrs,
        syn::Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn item_is_cfg_test(item: &syn::Item) -> bool {
    has_cfg_test_attr(item_attrs(item))
}

fn eval_static_str_tokens(stream: TokenStream, manifest_dir: Option<&Path>) -> Option<String> {
    eval_static_str_tokens_inner(stream, manifest_dir, false)
}

fn eval_concat_literal_tokens(tokens: &[TokenTree], allow_concat_literals: bool) -> Option<String> {
    if tokens.len() == 1 && matches!(tokens[0], TokenTree::Literal(_)) {
        let single: TokenStream = tokens.iter().cloned().collect();
        if let Ok(lit) = syn::parse2::<syn::LitStr>(single.clone()) {
            return Some(lit.value());
        }
        if allow_concat_literals && let Ok(lit) = syn::parse2::<syn::Lit>(single) {
            return match lit {
                syn::Lit::Str(s) => Some(s.value()),
                syn::Lit::Char(c) => Some(c.value().to_string()),
                syn::Lit::Int(i) => Some(
                    i.base10_parse::<u128>()
                        .map_or_else(|_| i.base10_digits().to_owned(), |v| v.to_string()),
                ),
                syn::Lit::Float(f) => Some(f.base10_digits().to_owned()),
                syn::Lit::Bool(b) => Some(b.value.to_string()),
                _ => None,
            };
        }
    }
    if allow_concat_literals && tokens.len() == 1 && matches!(tokens[0], TokenTree::Ident(_)) {
        let single: TokenStream = tokens.iter().cloned().collect();
        if let Ok(lit) = syn::parse2::<syn::LitBool>(single) {
            return Some(lit.value.to_string());
        }
    }
    if allow_concat_literals
        && tokens.len() == 2
        && matches!(&tokens[0], TokenTree::Punct(p) if p.as_char() == '-')
        && matches!(tokens[1], TokenTree::Literal(_))
    {
        let lit_stream: TokenStream = std::iter::once(tokens[1].clone()).collect();
        if let Ok(lit) = syn::parse2::<syn::Lit>(lit_stream) {
            return match lit {
                syn::Lit::Int(i) => Some(format!(
                    "-{}",
                    i.base10_parse::<u128>()
                        .map_or_else(|_| i.base10_digits().to_owned(), |v| v.to_string())
                )),
                syn::Lit::Float(f) => Some(format!("-{}", f.base10_digits())),
                _ => None,
            };
        }
    }
    None
}

fn eval_static_str_tokens_inner(
    stream: TokenStream,
    manifest_dir: Option<&Path>,
    allow_concat_literals: bool,
) -> Option<String> {
    let mut tokens: Vec<TokenTree> = stream.into_iter().collect();
    if matches!(tokens.last(), Some(TokenTree::Punct(p)) if p.as_char() == ',') {
        drop(tokens.pop());
    }
    if let Some(lit) = eval_concat_literal_tokens(&tokens, allow_concat_literals) {
        return Some(lit);
    }
    let mut idx = 0;
    if matches!(
        tokens.get(idx..idx + 2),
        Some([TokenTree::Punct(p1), TokenTree::Punct(p2)])
            if p1.as_char() == ':' && p2.as_char() == ':'
    ) {
        idx += 2;
    }
    if matches!(
        tokens.get(idx..idx + 3),
        Some([TokenTree::Ident(ns), TokenTree::Punct(p1), TokenTree::Punct(p2)])
            if matches!(unraw_ident(ns).as_str(), "core" | "std")
                && p1.as_char() == ':'
                && p2.as_char() == ':'
    ) {
        idx += 3;
    }
    let [TokenTree::Ident(name), TokenTree::Punct(bang), TokenTree::Group(group)] =
        tokens.get(idx..)?
    else {
        return None;
    };
    if bang.as_char() != '!' {
        return None;
    }
    match unraw_ident(name).as_str() {
        "concat" => {
            let mut out = String::new();
            let mut part = Vec::new();
            for tt in group.stream() {
                if matches!(&tt, TokenTree::Punct(p) if p.as_char() == ',') {
                    if !part.is_empty() {
                        out.push_str(&eval_static_str_tokens_inner(
                            part.drain(..).collect(),
                            manifest_dir,
                            true,
                        )?);
                    }
                } else {
                    part.push(tt);
                }
            }
            if !part.is_empty() {
                out.push_str(&eval_static_str_tokens_inner(
                    part.into_iter().collect(),
                    manifest_dir,
                    true,
                )?);
            }
            Some(out)
        }
        "env" => {
            let mut first_arg = Vec::new();
            for tt in group.stream() {
                if matches!(&tt, TokenTree::Punct(p) if p.as_char() == ',') {
                    break;
                }
                first_arg.push(tt);
            }
            let var =
                eval_static_str_tokens_inner(first_arg.into_iter().collect(), manifest_dir, false)?;
            if var == "CARGO_MANIFEST_DIR" {
                manifest_dir.and_then(Path::to_str).map(str::to_owned)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_include_macro_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    matches!(seg_refs.as_slice(), ["include"] | ["core" | "std", "include"])
}

fn resolve_include_macro_file_strict(
    mac: &syn::Macro,
    file_dir: &Path,
    manifest_dir: &Path,
    source_file: &Path,
) -> Result<Option<PathBuf>, String> {
    if !is_include_macro_path(&mac.path) {
        return Ok(None);
    }
    let line = mac.path.segments.first().map_or(1, |s| s.ident.span().start().line);
    let Some(rel) = eval_static_str_tokens(mac.tokens.clone(), Some(manifest_dir)) else {
        return Err(format!(
            "unsupported `include!` path expression in `{}:{line}`: fail-closed discovery requires string/concat/CARGO_MANIFEST_DIR literals",
            source_file.display(),
        ));
    };
    let resolved = file_dir.join(rel);
    if !resolved.is_file() {
        return Err(format!(
            "`include!` target `{}` referenced from `{}:{line}` does not exist",
            resolved.display(),
            source_file.display(),
        ));
    }
    Ok(Some(resolved))
}

fn collect_mod_path_candidates_from_meta(
    meta: &syn::Meta,
    inherited_cfg: &CfgExpr,
    source_file: &Path,
    out: &mut Vec<(CfgExpr, String)>,
) -> Result<(), String> {
    if !inherited_cfg.is_possibly_satisfiable() {
        return Ok(());
    }
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if seg_refs.as_slice() == ["path"] {
        if let syn::Meta::NameValue(nv) = meta
            && let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(lit), .. }) = &nv.value
        {
            out.push((inherited_cfg.clone(), lit.value()));
            return Ok(());
        }
        return Err(format!(
            "unsupported `#[path = ...]` attribute form in `{}`: expected string literal",
            source_file.display()
        ));
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let syn::Meta::List(list) = meta
        && let Some((pred, metas)) = parse_cfg_attr_args(list.tokens.clone())
    {
        let combined = CfgExpr::and(inherited_cfg.clone(), pred);
        if combined.is_possibly_satisfiable() {
            for nested in &metas {
                collect_mod_path_candidates_from_meta(nested, &combined, source_file, out)?;
            }
        }
    }
    Ok(())
}

fn extract_all_mod_path_attrs(
    attrs: &[syn::Attribute],
    mod_cfg: &CfgExpr,
    source_file: &Path,
) -> Result<Vec<(CfgExpr, String)>, String> {
    let mut out = Vec::new();
    for attr in attrs {
        collect_mod_path_candidates_from_meta(&attr.meta, mod_cfg, source_file, &mut out)?;
    }
    Ok(out)
}

fn resolve_out_of_line_mod_files_all(
    item_mod: &syn::ItemMod,
    path_attr_dir: &Path,
    submod_dir: &Path,
    source_file: &Path,
    mod_cfg: &CfgExpr,
) -> Result<Vec<(PathBuf, bool, CfgExpr)>, String> {
    let path_attrs = extract_all_mod_path_attrs(&item_mod.attrs, mod_cfg, source_file)?;
    let mut resolved: Vec<(PathBuf, bool, CfgExpr)> = Vec::new();
    let mut index_by_key: BTreeMap<(PathBuf, bool), usize> = BTreeMap::new();
    let mut push_if_file = |candidate: PathBuf, is_path_attr: bool, cfg: CfgExpr| {
        if cfg.is_possibly_satisfiable() && candidate.is_file() {
            let canonical = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
            if let Some(&idx) = index_by_key.get(&(canonical.clone(), is_path_attr)) {
                resolved[idx].2 = CfgExpr::or(resolved[idx].2.clone(), cfg);
            } else {
                index_by_key.insert((canonical, is_path_attr), resolved.len());
                resolved.push((candidate, is_path_attr, cfg));
            }
        }
    };
    let mut default_cfg = mod_cfg.clone();
    for (branch_cfg, rel) in &path_attrs {
        push_if_file(path_attr_dir.join(rel), true, branch_cfg.clone());
        default_cfg = CfgExpr::and(default_cfg, branch_cfg.clone().negate());
    }
    if default_cfg.is_possibly_satisfiable() {
        let name = unraw_ident(&item_mod.ident);
        let direct = submod_dir.join(format!("{name}.rs"));
        if direct.is_file() {
            push_if_file(direct, false, default_cfg);
        } else {
            let nested = submod_dir.join(&name).join("mod.rs");
            if nested.is_file() {
                push_if_file(nested, false, default_cfg);
            }
        }
    }
    Ok(resolved)
}

fn resolve_inline_mod_dirs(
    item_mod: &syn::ItemMod,
    path_attr_dir: &Path,
    submod_dir: &Path,
    source_file: &Path,
    mod_cfg: &CfgExpr,
) -> Result<Vec<(PathBuf, CfgExpr)>, String> {
    let path_attrs = extract_all_mod_path_attrs(&item_mod.attrs, mod_cfg, source_file)?;
    let mut dirs: Vec<(PathBuf, CfgExpr)> = Vec::new();
    let mut default_cfg = mod_cfg.clone();
    for (branch_cfg, rel) in &path_attrs {
        let dir = path_attr_dir.join(rel);
        if let Some(existing) = dirs.iter_mut().find(|(existing_dir, _)| *existing_dir == dir) {
            existing.1 = CfgExpr::or(existing.1.clone(), branch_cfg.clone());
        } else {
            dirs.push((dir, branch_cfg.clone()));
        }
        default_cfg = CfgExpr::and(default_cfg, branch_cfg.clone().negate());
    }
    if default_cfg.is_possibly_satisfiable() {
        let default_dir = submod_dir.join(unraw_ident(&item_mod.ident));
        if let Some(existing) =
            dirs.iter_mut().find(|(existing_dir, _)| *existing_dir == default_dir)
        {
            existing.1 = CfgExpr::or(existing.1.clone(), default_cfg);
        } else {
            dirs.push((default_dir, default_cfg));
        }
    }
    Ok(dirs)
}

fn is_verus_item_macro_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    matches!(
        seg_refs.as_slice(),
        ["verus"] | ["verin" | "builtin_macros", "verus"] | ["vstd", "prelude", "verus"]
    )
}

fn is_compile_error_macro_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    matches!(seg_refs.as_slice(), ["compile_error"] | ["core" | "std", "compile_error"])
}

fn is_safe_trait_discovery_metavar_kind(kind: &str) -> bool {
    matches!(kind, "ty" | "literal" | "lifetime" | "path" | "pat" | "pat_param" | "vis" | "meta")
}

fn body_may_emit_trait_or_mod(
    stream: TokenStream,
    bindings: &BTreeMap<String, BTreeSet<String>>,
) -> bool {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (idx, tt) in tokens.iter().enumerate() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '$' => {
                if let Some(TokenTree::Ident(var)) = tokens.get(idx + 1) {
                    let var_name = unraw_ident(var);
                    if var_name != "crate" {
                        let Some(kinds) = bindings.get(&var_name) else {
                            return true;
                        };
                        if kinds.is_empty()
                            || kinds.iter().any(|k| !is_safe_trait_discovery_metavar_kind(k))
                        {
                            return true;
                        }
                    }
                }
            }
            TokenTree::Ident(ident) => {
                let text = unraw_ident(ident);
                if matches!(text.as_str(), "trait" | "mod" | "include") {
                    return true;
                }
                if matches!(tokens.get(idx + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!') {
                    return true;
                }
            }
            TokenTree::Group(group) => {
                if body_may_emit_trait_or_mod(group.stream(), bindings) {
                    return true;
                }
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
    false
}

fn macro_rules_arm_may_emit_trait_or_mod(matcher: TokenStream, body: TokenStream) -> bool {
    let mut bindings = BTreeMap::new();
    collect_matcher_metavars(matcher, &mut bindings);
    body_may_emit_trait_or_mod(body, &bindings)
}

fn meta_has_macro_use(meta: &syn::Meta, inherited_cfg: &CfgExpr) -> bool {
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if seg_refs.as_slice() == ["macro_use"] {
        return true;
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let syn::Meta::List(list) = meta
        && let Some((pred, metas)) = parse_cfg_attr_args(list.tokens.clone())
    {
        let combined = CfgExpr::and(inherited_cfg.clone(), pred);
        if combined.is_possibly_satisfiable() {
            return metas.iter().any(|nested| meta_has_macro_use(nested, &combined));
        }
    }
    false
}

fn has_macro_use_attr(attrs: &[syn::Attribute], inherited_cfg: &CfgExpr) -> bool {
    attrs.iter().any(|attr| meta_has_macro_use(&attr.meta, inherited_cfg))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MacroSafetyEntry {
    cfg: CfgExpr,
    is_safe: bool,
}

type MacroSafetyMap = BTreeMap<String, Vec<MacroSafetyEntry>>;

fn record_macro_safety(
    macro_safety: &mut MacroSafetyMap,
    name: String,
    def_cfg: &CfgExpr,
    is_safe: bool,
) {
    if !def_cfg.is_possibly_satisfiable() {
        return;
    }
    let entries = macro_safety.entry(name).or_default();
    let not_def = def_cfg.clone().negate();
    let mut kept = Vec::with_capacity(entries.len() + 1);
    for mut entry in entries.drain(..) {
        entry.cfg = CfgExpr::and(entry.cfg, not_def.clone());
        if entry.cfg.is_possibly_satisfiable() {
            kept.push(entry);
        }
    }
    kept.push(MacroSafetyEntry { cfg: def_cfg.clone(), is_safe });
    *entries = kept;
}

fn is_macro_safe_under_cfg(
    macro_safety: &MacroSafetyMap,
    name: &str,
    invoke_cfg: &CfgExpr,
) -> bool {
    let Some(entries) = macro_safety.get(name) else {
        return false;
    };
    let mut safe_covered = CfgExpr::False;
    for entry in entries {
        let active = CfgExpr::and(invoke_cfg.clone(), entry.cfg.clone());
        if !active.is_possibly_satisfiable() {
            continue;
        }
        if !entry.is_safe {
            return false;
        }
        safe_covered = CfgExpr::or(safe_covered, entry.cfg.clone());
    }
    let uncovered = CfgExpr::and(invoke_cfg.clone(), safe_covered.negate());
    uncovered.satisfiability() == Satisfiability::Unsat
}

fn merge_macro_use_exports(
    parent_macros: &mut MacroSafetyMap,
    child_macros: &MacroSafetyMap,
    before_child: &MacroSafetyMap,
    branch_cfg: &CfgExpr,
) {
    for (name, child_entries) in child_macros {
        if before_child.get(name) == Some(child_entries) {
            continue;
        }
        let parent_entries = parent_macros.entry(name.clone()).or_default();
        let not_branch = branch_cfg.clone().negate();
        let mut merged = Vec::new();
        for mut entry in parent_entries.drain(..) {
            entry.cfg = CfgExpr::and(entry.cfg, not_branch.clone());
            if entry.cfg.is_possibly_satisfiable() {
                merged.push(entry);
            }
        }
        for entry in child_entries {
            let scoped = CfgExpr::and(entry.cfg.clone(), branch_cfg.clone());
            if scoped.is_possibly_satisfiable() {
                merged.push(MacroSafetyEntry { cfg: scoped, is_safe: entry.is_safe });
            }
        }
        *parent_entries = merged;
    }
}

fn token_stream_has_pub_trait_or_mod_or_include(stream: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (idx, tt) in tokens.iter().enumerate() {
        match tt {
            TokenTree::Ident(ident) => {
                let text = unraw_ident(ident);
                if text == "pub"
                    && matches!(tokens.get(idx + 1), Some(TokenTree::Ident(next)) if unraw_ident(next) == "trait")
                {
                    return true;
                }
                if text == "include"
                    && matches!(tokens.get(idx + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
                {
                    return true;
                }
                if text == "mod" && matches!(tokens.get(idx + 1), Some(TokenTree::Ident(_))) {
                    return true;
                }
            }
            TokenTree::Group(group) => {
                if token_stream_has_pub_trait_or_mod_or_include(group.stream()) {
                    return true;
                }
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
    false
}

fn collect_crate_entry_files(pkg_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let src_dir = pkg_dir.join("src");
    let mut roots = Vec::new();
    let mut seen_canonical = BTreeSet::new();
    let mut push_root = |candidate: PathBuf| {
        if candidate.is_file() {
            let canonical = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
            if seen_canonical.insert(canonical) {
                roots.push(candidate);
            }
        }
    };

    let mut has_explicit_lib = false;
    let mut autolib = true;
    let mut autobins = true;
    let manifest_path = pkg_dir.join("Cargo.toml");
    if manifest_path.is_file() {
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let table: toml::Table = toml::from_str(&raw)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        let pkg_table = table.get("package").and_then(toml::Value::as_table);
        let pkg_name = pkg_table.and_then(|pkg| pkg.get("name")).and_then(toml::Value::as_str);
        if let Some(flag) =
            pkg_table.and_then(|pkg| pkg.get("autolib")).and_then(toml::Value::as_bool)
        {
            autolib = flag;
        }
        if let Some(flag) =
            pkg_table.and_then(|pkg| pkg.get("autobins")).and_then(toml::Value::as_bool)
        {
            autobins = flag;
        }
        if let Some(lib_table) = table.get("lib").and_then(toml::Value::as_table) {
            has_explicit_lib = true;
            if let Some(lib_path) = lib_table.get("path").and_then(toml::Value::as_str) {
                push_root(pkg_dir.join(lib_path));
            } else {
                push_root(src_dir.join("lib.rs"));
            }
        }
        if let Some(bins) = table.get("bin").and_then(toml::Value::as_array) {
            for bin in bins {
                let Some(bin_table) = bin.as_table() else {
                    continue;
                };
                if let Some(path) = bin_table.get("path").and_then(toml::Value::as_str) {
                    push_root(pkg_dir.join(path));
                } else if let Some(name) = bin_table.get("name").and_then(toml::Value::as_str) {
                    push_root(src_dir.join("bin").join(format!("{name}.rs")));
                    push_root(src_dir.join("bin").join(name).join("main.rs"));
                    if pkg_name.is_none() || pkg_name == Some(name) {
                        push_root(src_dir.join("main.rs"));
                    }
                }
            }
        }
    }

    if !has_explicit_lib && autolib {
        push_root(src_dir.join("lib.rs"));
    }
    if autobins {
        push_root(src_dir.join("main.rs"));
        let bin_dir = src_dir.join("bin");
        if bin_dir.is_dir() {
            let mut bin_entries: Vec<PathBuf> = fs::read_dir(&bin_dir)
                .map_err(|err| format!("failed to read `{}`: {err}", bin_dir.display()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| format!("failed to read directory entry: {err}"))?
                .into_iter()
                .map(|entry| entry.path())
                .collect();
            bin_entries.sort();
            for entry in bin_entries {
                if entry.is_file() && entry.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                    push_root(entry);
                } else if entry.is_dir() {
                    push_root(entry.join("main.rs"));
                }
            }
        }
    }
    Ok(roots)
}

#[derive(Debug, Clone)]
struct DiscoveredPubTrait {
    mod_path: Vec<String>,
    trait_name: String,
    file: PathBuf,
    canonical_file: PathBuf,
    line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExportBinding {
    Local(Vec<String>),
    Opaque,
}

#[derive(Debug, Default)]
struct CrateModuleExportInfo {
    local_defs: BTreeMap<String, (Vec<String>, bool)>,
    private_aliases: BTreeMap<String, Vec<String>>,
    explicit_pub_uses: Vec<(String, Vec<String>, bool)>,
    glob_pub_uses: Vec<(Vec<String>, bool)>,
}

type ModuleExportMap = BTreeMap<Vec<String>, BTreeMap<String, ExportBinding>>;

#[derive(Debug, Default)]
struct CrateExportGraph {
    modules: BTreeMap<Vec<String>, CrateModuleExportInfo>,
}

impl CrateExportGraph {
    fn record_from_module_items(
        &mut self,
        mod_path: &[String],
        items: &[syn::Item],
        inherited_cfg: &CfgExpr,
    ) {
        let entry = self.modules.entry(mod_path.to_vec()).or_default();
        for item in items {
            if conjoin_attrs_cfg(inherited_cfg, item_attrs(item)).is_none() {
                continue;
            }
            let (local_ident, is_pub_mod) = match item {
                syn::Item::Trait(i) => (Some(&i.ident), false),
                syn::Item::TraitAlias(i) => (Some(&i.ident), false),
                syn::Item::Struct(i) => (Some(&i.ident), false),
                syn::Item::Enum(i) => (Some(&i.ident), false),
                syn::Item::Union(i) => (Some(&i.ident), false),
                syn::Item::Type(i) => (Some(&i.ident), false),
                syn::Item::Mod(i) => (Some(&i.ident), matches!(i.vis, syn::Visibility::Public(_))),
                _ => (None, false),
            };
            if let Some(ident) = local_ident {
                let name = unraw_ident(ident);
                let mut full = mod_path.to_vec();
                full.push(name.clone());
                entry
                    .local_defs
                    .entry(name)
                    .and_modify(|(_, prev_pub)| *prev_pub |= is_pub_mod)
                    .or_insert((full, is_pub_mod));
            }
        }
        for binding in collect_item_use_bindings(
            items
                .iter()
                .filter(|item| conjoin_attrs_cfg(inherited_cfg, item_attrs(item)).is_some()),
        ) {
            if binding.path.is_empty() {
                continue;
            }
            if binding.is_exported {
                if let Some(local) = binding.local_name {
                    entry.explicit_pub_uses.push((local, binding.path, binding.leading_colon));
                } else {
                    let glob = (binding.path, binding.leading_colon);
                    if !entry.glob_pub_uses.contains(&glob) {
                        entry.glob_pub_uses.push(glob);
                    }
                }
            } else if !binding.leading_colon
                && let Some(local) = binding.local_name
            {
                entry.private_aliases.insert(local, binding.path);
            }
        }
    }

    fn normalize_use_path(
        mod_path: &[String],
        raw: &[String],
        leading_colon: bool,
        mod_info: &CrateModuleExportInfo,
    ) -> Option<Vec<String>> {
        if leading_colon || raw.is_empty() {
            return None;
        }
        let mut expanded = raw.to_vec();
        for _ in 0..8 {
            let first = expanded.first()?;
            let Some(rep) = mod_info.private_aliases.get(first) else {
                break;
            };
            if rep.first() == Some(first) {
                break;
            }
            let mut next = rep.clone();
            next.extend(expanded.iter().skip(1).cloned());
            expanded = next;
        }
        let first = expanded.first().map(String::as_str)?;
        match first {
            "crate" => Some(expanded[1..].to_vec()),
            "self" => {
                let mut out = mod_path.to_vec();
                out.extend(expanded[1..].iter().cloned());
                Some(out)
            }
            "super" => {
                let super_count = expanded.iter().take_while(|seg| seg.as_str() == "super").count();
                if super_count > mod_path.len() {
                    return None;
                }
                let mut out = mod_path[..mod_path.len() - super_count].to_vec();
                out.extend(expanded[super_count..].iter().cloned());
                Some(out)
            }
            _ if mod_path.is_empty() => Some(expanded),
            _ if mod_info.local_defs.contains_key(first) => {
                let mut out = mod_path.to_vec();
                out.extend(expanded);
                Some(out)
            }
            _ => None,
        }
    }

    fn resolve_in_crate(
        explicit_exports: &ModuleExportMap,
        glob_exports: &ModuleExportMap,
        path: &[String],
    ) -> Option<ExportBinding> {
        let mut cur = Vec::new();
        for seg in path {
            let found = explicit_exports
                .get(&cur)
                .and_then(|map| map.get(seg))
                .or_else(|| glob_exports.get(&cur).and_then(|map| map.get(seg)));
            match found {
                Some(ExportBinding::Local(next)) => cur = next.clone(),
                Some(ExportBinding::Opaque) => return Some(ExportBinding::Opaque),
                None => return None,
            }
        }
        Some(ExportBinding::Local(cur))
    }

    fn resolve_reexports(&self) -> (ModuleExportMap, ModuleExportMap) {
        let mut explicit_exports: ModuleExportMap = BTreeMap::new();
        let mut glob_exports: ModuleExportMap = BTreeMap::new();
        for (mod_path, info) in &self.modules {
            let entry = explicit_exports.entry(mod_path.clone()).or_default();
            for (name, (canonical, _)) in &info.local_defs {
                entry.insert(name.clone(), ExportBinding::Local(canonical.clone()));
            }
            glob_exports.entry(mod_path.clone()).or_default();
        }

        let max_iters = (self.modules.len() * 2 + 4).max(16);
        for _ in 0..max_iters {
            let mut changed = false;
            for (mod_path, info) in &self.modules {
                for (local_name, raw_path, leading_colon) in &info.explicit_pub_uses {
                    let resolved =
                        Self::normalize_use_path(mod_path, raw_path, *leading_colon, info)
                            .and_then(|p| {
                                Self::resolve_in_crate(&explicit_exports, &glob_exports, &p)
                            })
                            .unwrap_or(ExportBinding::Opaque);
                    let exp_map = explicit_exports.entry(mod_path.clone()).or_default();
                    if exp_map.get(local_name) != Some(&resolved) {
                        exp_map.insert(local_name.clone(), resolved);
                        changed = true;
                    }
                }
            }
            let mut next_glob_exports: ModuleExportMap = BTreeMap::new();
            for (mod_path, info) in &self.modules {
                let g_map = next_glob_exports.entry(mod_path.clone()).or_default();
                for (raw_path, leading_colon) in &info.glob_pub_uses {
                    let Some(local_path) =
                        Self::normalize_use_path(mod_path, raw_path, *leading_colon, info)
                    else {
                        continue;
                    };
                    let Some(ExportBinding::Local(target_mod)) =
                        Self::resolve_in_crate(&explicit_exports, &glob_exports, &local_path)
                    else {
                        continue;
                    };
                    let mut target_items: BTreeMap<String, ExportBinding> = BTreeMap::new();
                    if let Some(t_globs) = glob_exports.get(&target_mod) {
                        for (k, v) in t_globs {
                            target_items.insert(k.clone(), v.clone());
                        }
                    }
                    if let Some(t_exp) = explicit_exports.get(&target_mod) {
                        for (k, v) in t_exp {
                            target_items.insert(k.clone(), v.clone());
                        }
                    }
                    for (name, binding) in target_items {
                        if explicit_exports.get(mod_path).is_some_and(|exp| exp.contains_key(&name))
                        {
                            continue;
                        }
                        match g_map.get(&name) {
                            None => {
                                g_map.insert(name, binding);
                            }
                            Some(existing) if existing != &binding => {
                                g_map.insert(name, ExportBinding::Opaque);
                            }
                            Some(_) => {}
                        }
                    }
                }
            }
            if next_glob_exports != glob_exports {
                glob_exports = next_glob_exports;
                changed = true;
            }
            if !changed {
                break;
            }
        }
        (explicit_exports, glob_exports)
    }

    fn public_export_paths_for(
        &self,
        crate_ident: &str,
        rel_target: &[String],
    ) -> Vec<Vec<String>> {
        self.export_paths_for(crate_ident, rel_target, false)
    }

    fn export_paths_for(
        &self,
        crate_ident: &str,
        rel_target: &[String],
        include_private_mods: bool,
    ) -> Vec<Vec<String>> {
        let (explicit_exports, glob_exports) = self.resolve_reexports();
        let mut results = Vec::new();
        let mut queue: Vec<(Vec<String>, Vec<String>)> = vec![(Vec::new(), Vec::new())];
        let mut visited: BTreeSet<(Vec<String>, Vec<String>)> = BTreeSet::new();

        while let Some((public_prefix, mod_path)) = queue.pop() {
            if !visited.insert((public_prefix.clone(), mod_path.clone())) {
                continue;
            }
            let mod_info = self.modules.get(&mod_path);
            let mut effective: BTreeMap<String, (ExportBinding, bool)> = BTreeMap::new();
            if let Some(g_map) = glob_exports.get(&mod_path) {
                for (name, binding) in g_map {
                    effective.insert(name.clone(), (binding.clone(), true));
                }
            }
            if let Some(e_map) = explicit_exports.get(&mod_path) {
                for (name, binding) in e_map {
                    let is_pub_reexport = mod_info.is_some_and(|info| {
                        info.explicit_pub_uses.iter().any(|(n, _, _)| n == name)
                    });
                    let is_pub_mod = mod_info
                        .and_then(|info| info.local_defs.get(name))
                        .is_some_and(|(_, is_pub)| *is_pub);
                    effective
                        .insert(name.clone(), (binding.clone(), is_pub_reexport || is_pub_mod));
                }
            }
            for (name, (binding, is_pub_edge)) in effective {
                let ExportBinding::Local(dest) = binding else {
                    continue;
                };
                if dest.as_slice() == rel_target {
                    let mut full = Vec::with_capacity(2 + public_prefix.len());
                    full.push(crate_ident.to_owned());
                    full.extend(public_prefix.iter().cloned());
                    full.push(name.clone());
                    if !results.contains(&full) {
                        results.push(full);
                    }
                }
                if (is_pub_edge || include_private_mods)
                    && self.modules.contains_key(&dest)
                    && public_prefix.len() < 8
                {
                    let mut next_prefix = public_prefix.clone();
                    next_prefix.push(name);
                    queue.push((next_prefix, dest));
                }
            }
        }
        if include_private_mods {
            let mut canonical = Vec::with_capacity(1 + rel_target.len());
            canonical.push(crate_ident.to_owned());
            canonical.extend(rel_target.iter().cloned());
            if !results.contains(&canonical) {
                results.push(canonical);
            }
        }
        results
    }
}

fn format_mod_path(pkg_name: &str, mod_path: &[String]) -> String {
    if mod_path.is_empty() {
        pkg_name.to_owned()
    } else {
        format!("{pkg_name}::{}", mod_path.join("::"))
    }
}

fn collect_crate_pub_traits(
    pkg_dir: &Path,
    out: &mut Vec<DiscoveredPubTrait>,
    reexports: &mut CrateExportGraph,
) -> Result<(), String> {
    let mut active_stack = BTreeSet::new();
    for entry in collect_crate_entry_files(pkg_dir)? {
        let mut macro_safety = BTreeMap::new();
        collect_pub_traits_in_file(
            pkg_dir,
            &entry,
            true,
            &[],
            &CfgExpr::True,
            &mut macro_safety,
            &mut active_stack,
            reexports,
            out,
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree trait discovery threads explicit crate, module path, cfg, macro scope, and cycle guard"
)]
fn collect_pub_traits_in_file(
    pkg_dir: &Path,
    file: &Path,
    is_root_or_path_attr: bool,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    macro_safety: &mut MacroSafetyMap,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<(), String> {
    let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let result = (|| {
        let content = fs::read_to_string(file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", file.display()))?;
        let Some(file_cfg) = conjoin_attrs_cfg(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let file_dir = file.parent().unwrap_or_else(|| Path::new(""));
        let (path_attr_dir, submod_dir) =
            module_search_dirs_for_known_root(file, is_root_or_path_attr);
        collect_pub_traits_in_items(
            pkg_dir,
            file,
            &canonical,
            file_dir,
            &path_attr_dir,
            &submod_dir,
            mod_path,
            &file_cfg,
            &parsed.items,
            macro_safety,
            active_stack,
            reexports,
            out,
        )
    })();
    active_stack.remove(&canonical);
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree trait discovery threads explicit module path, directories, cfg, macro scope, and cycle guard"
)]
fn collect_pub_traits_in_items(
    pkg_dir: &Path,
    file: &Path,
    canonical_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    items: &[syn::Item],
    macro_safety: &mut MacroSafetyMap,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<(), String> {
    reexports.record_from_module_items(mod_path, items, inherited_cfg);
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Trait(item_trait) => {
                if matches!(item_trait.vis, syn::Visibility::Public(_)) {
                    let line = item_trait.ident.span().start().line;
                    out.push(DiscoveredPubTrait {
                        mod_path: mod_path.to_vec(),
                        trait_name: unraw_ident(&item_trait.ident),
                        file: file.to_path_buf(),
                        canonical_file: canonical_file.to_path_buf(),
                        line,
                    });
                }
            }
            syn::Item::Mod(item_mod) => {
                collect_pub_traits_in_mod(
                    pkg_dir,
                    file,
                    canonical_file,
                    file_dir,
                    path_attr_dir,
                    submod_dir,
                    mod_path,
                    &item_cfg,
                    item_mod,
                    macro_safety,
                    active_stack,
                    reexports,
                    out,
                )?;
            }
            syn::Item::Macro(item_macro) => {
                collect_pub_traits_in_item_macro(
                    pkg_dir,
                    file,
                    file_dir,
                    mod_path,
                    &item_cfg,
                    item_macro,
                    macro_safety,
                    active_stack,
                    reexports,
                    out,
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree trait discovery threads explicit module path, directories, cfg, macro scope, and cycle guard"
)]
fn collect_pub_traits_in_mod(
    pkg_dir: &Path,
    file: &Path,
    canonical_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    item_cfg: &CfgExpr,
    item_mod: &syn::ItemMod,
    macro_safety: &mut MacroSafetyMap,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<(), String> {
    let mut child_mod_path = mod_path.to_vec();
    child_mod_path.push(unraw_ident(&item_mod.ident));
    let export_macros = has_macro_use_attr(&item_mod.attrs, item_cfg);
    let before_child = macro_safety.clone();
    if let Some((_, mod_items)) = &item_mod.content {
        for (inner_dir, branch_cfg) in
            resolve_inline_mod_dirs(item_mod, path_attr_dir, submod_dir, file, item_cfg)?
        {
            let mut child_macros = before_child.clone();
            collect_pub_traits_in_items(
                pkg_dir,
                file,
                canonical_file,
                file_dir,
                &inner_dir,
                &inner_dir,
                &child_mod_path,
                &branch_cfg,
                mod_items,
                &mut child_macros,
                active_stack,
                reexports,
                out,
            )?;
            if export_macros {
                merge_macro_use_exports(macro_safety, &child_macros, &before_child, &branch_cfg);
            }
        }
    } else {
        for (mod_file, is_path_attr, branch_cfg) in
            resolve_out_of_line_mod_files_all(item_mod, path_attr_dir, submod_dir, file, item_cfg)?
        {
            let mut child_macros = before_child.clone();
            collect_pub_traits_in_file(
                pkg_dir,
                &mod_file,
                is_path_attr,
                &child_mod_path,
                &branch_cfg,
                &mut child_macros,
                active_stack,
                reexports,
                out,
            )?;
            if export_macros {
                merge_macro_use_exports(macro_safety, &child_macros, &before_child, &branch_cfg);
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "item-macro trait discovery threads explicit crate, module path, cfg, macro scope, and cycle guard"
)]
fn collect_pub_traits_in_item_macro(
    pkg_dir: &Path,
    file: &Path,
    file_dir: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    item_macro: &syn::ItemMacro,
    macro_safety: &mut MacroSafetyMap,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<(), String> {
    if is_macro_rules_path(&item_macro.mac.path) {
        if let Some(name) = &item_macro.ident {
            let arms = extract_macro_rules_arms(item_macro.mac.tokens.clone());
            let is_safe = !arms.is_empty()
                && arms
                    .into_iter()
                    .all(|(matcher, body)| !macro_rules_arm_may_emit_trait_or_mod(matcher, body));
            record_macro_safety(macro_safety, unraw_ident(name), inherited_cfg, is_safe);
        }
        return Ok(());
    }
    if let Some(inc_file) =
        resolve_include_macro_file_strict(&item_macro.mac, file_dir, pkg_dir, file)?
    {
        return collect_pub_traits_in_file(
            pkg_dir,
            &inc_file,
            true,
            mod_path,
            inherited_cfg,
            macro_safety,
            active_stack,
            reexports,
            out,
        );
    }
    if is_compile_error_macro_path(&item_macro.mac.path) {
        return Ok(());
    }
    if is_verus_item_macro_path(&item_macro.mac.path) {
        if token_stream_has_pub_trait_or_mod_or_include(item_macro.mac.tokens.clone()) {
            let line =
                item_macro.mac.path.segments.first().map_or(1, |s| s.ident.span().start().line);
            return Err(format!(
                "unsupported `verus!` block containing `pub trait`, `mod`, or `include!` in `{}:{line}`",
                file.display()
            ));
        }
        return Ok(());
    }
    if item_macro.mac.path.leading_colon.is_none()
        && item_macro.mac.path.segments.len() == 1
        && let Some(first) = item_macro.mac.path.segments.first()
        && is_macro_safe_under_cfg(macro_safety, &unraw_ident(&first.ident), inherited_cfg)
    {
        return Ok(());
    }
    let macro_name = item_macro
        .mac
        .path
        .segments
        .iter()
        .map(|seg| unraw_ident(&seg.ident))
        .collect::<Vec<_>>()
        .join("::");
    let line = item_macro.mac.path.segments.first().map_or(1, |s| s.ident.span().start().line);
    Err(format!(
        "unsupported item macro invocation `{macro_name}!` in `{}:{line}` could hide `pub trait` or `mod` declarations",
        file.display()
    ))
}

const MAX_IMPORT_CANDIDATES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportTarget {
    path: Vec<String>,
    absolute: bool,
    cfg: CfgExpr,
}

fn push_unique_resolved_bounded(
    out: &mut Vec<(Vec<String>, CfgExpr)>,
    path: Vec<String>,
    cfg: CfgExpr,
    limit: usize,
) -> Result<(), String> {
    if path.is_empty() || !cfg.is_possibly_satisfiable() {
        return Ok(());
    }
    if let Some((_, existing_cfg)) = out.iter_mut().find(|(p, _)| *p == path) {
        *existing_cfg = CfgExpr::or(existing_cfg.clone(), cfg);
        return Ok(());
    }
    if out.len() >= limit {
        return Err(format!(
            "incomplete import resolution: candidate count exceeded safety limit ({limit})"
        ));
    }
    out.push((path, cfg));
    Ok(())
}

fn push_unique_resolved(
    out: &mut Vec<(Vec<String>, CfgExpr)>,
    path: Vec<String>,
    cfg: CfgExpr,
) -> Result<(), String> {
    push_unique_resolved_bounded(out, path, cfg, MAX_IMPORT_CANDIDATES)
}

fn push_unique_target_bounded(
    out: &mut Vec<ImportTarget>,
    cand: ImportTarget,
    limit: usize,
) -> Result<(), String> {
    if cand.path.is_empty() || !cand.cfg.is_possibly_satisfiable() {
        return Ok(());
    }
    if let Some(existing) =
        out.iter_mut().find(|t| t.path == cand.path && t.absolute == cand.absolute)
    {
        existing.cfg = CfgExpr::or(existing.cfg.clone(), cand.cfg);
        return Ok(());
    }
    if out.len() >= limit {
        return Err(format!(
            "incomplete import resolution: target count exceeded safety limit ({limit})"
        ));
    }
    out.push(cand);
    Ok(())
}

fn push_unique_target(out: &mut Vec<ImportTarget>, cand: ImportTarget) -> Result<(), String> {
    push_unique_target_bounded(out, cand, MAX_IMPORT_CANDIDATES)
}

fn restrict_targets_by_not_cfg(targets: &mut Vec<ImportTarget>, shadow_cfg: &CfgExpr) {
    let not_shadow = shadow_cfg.clone().negate();
    let mut kept = Vec::with_capacity(targets.len());
    for mut target in targets.drain(..) {
        target.cfg = CfgExpr::and(target.cfg, not_shadow.clone());
        if target.cfg.is_possibly_satisfiable() {
            kept.push(target);
        }
    }
    *targets = kept;
}

#[derive(Debug, Clone)]
struct ImportScope {
    crate_ident: String,
    parent: Option<Box<Self>>,
    aliases: BTreeMap<String, Vec<ImportTarget>>,
    local_defs: BTreeMap<String, Vec<ImportTarget>>,
    super_glob_aliases: BTreeMap<String, Vec<ImportTarget>>,
    globs: Vec<ImportTarget>,
}

impl ImportScope {
    fn from_items(
        crate_ident: &str,
        parent: Option<&Self>,
        inherit_all_from_parent: bool,
        inherited_cfg: &CfgExpr,
        items: &[syn::Item],
    ) -> Result<Self, String> {
        let mut scope = if inherit_all_from_parent && let Some(parent_scope) = parent {
            parent_scope.clone()
        } else {
            Self {
                crate_ident: crate_ident.to_owned(),
                parent: parent.cloned().map(Box::new),
                aliases: BTreeMap::new(),
                local_defs: BTreeMap::new(),
                super_glob_aliases: BTreeMap::new(),
                globs: Vec::new(),
            }
        };
        scope.collect_items(inherited_cfg, items, inherit_all_from_parent)?;
        scope.resolve_chained_aliases()?;
        Ok(scope)
    }

    fn shadow_inherited_name(&mut self, name: &str, shadow_cfg: &CfgExpr) {
        if let Some(entries) = self.aliases.get_mut(name) {
            restrict_targets_by_not_cfg(entries, shadow_cfg);
        }
        if let Some(entries) = self.local_defs.get_mut(name) {
            restrict_targets_by_not_cfg(entries, shadow_cfg);
        }
        if let Some(entries) = self.super_glob_aliases.get_mut(name) {
            restrict_targets_by_not_cfg(entries, shadow_cfg);
        }
    }

    fn inherit_super_glob_from(
        &mut self,
        ancestor_levels: usize,
        item_cfg: &CfgExpr,
    ) -> Result<(), String> {
        let mut ancestor = self.parent.as_deref();
        for _ in 1..ancestor_levels {
            ancestor = ancestor.and_then(|s| s.parent.as_deref());
        }
        let Some(ancestor_scope) = ancestor else {
            return Ok(());
        };
        for map in [
            &ancestor_scope.aliases,
            &ancestor_scope.local_defs,
            &ancestor_scope.super_glob_aliases,
        ] {
            for (k, targets) in map {
                let slot = self.super_glob_aliases.entry(k.clone()).or_default();
                for target in targets {
                    let combined = CfgExpr::and(target.cfg.clone(), item_cfg.clone());
                    push_unique_target(
                        slot,
                        ImportTarget {
                            path: target.path.clone(),
                            absolute: target.absolute,
                            cfg: combined,
                        },
                    )?;
                }
            }
        }
        for g in &ancestor_scope.globs {
            let combined = CfgExpr::and(g.cfg.clone(), item_cfg.clone());
            push_unique_target(
                &mut self.globs,
                ImportTarget { path: g.path.clone(), absolute: g.absolute, cfg: combined },
            )?;
        }
        Ok(())
    }

    fn collect_items(
        &mut self,
        inherited_cfg: &CfgExpr,
        items: &[syn::Item],
        shadow_inherited: bool,
    ) -> Result<(), String> {
        let mut item_use_entries: Vec<(SynUseBinding, CfgExpr)> = Vec::new();
        for item in items {
            let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
                continue;
            };
            let local_ident = match item {
                syn::Item::Trait(i) => Some(&i.ident),
                syn::Item::TraitAlias(i) => Some(&i.ident),
                syn::Item::Struct(i) => Some(&i.ident),
                syn::Item::Enum(i) => Some(&i.ident),
                syn::Item::Union(i) => Some(&i.ident),
                syn::Item::Mod(i) => Some(&i.ident),
                syn::Item::Type(i) => Some(&i.ident),
                _ => None,
            };
            if let Some(ident) = local_ident {
                let name = unraw_ident(ident);
                if shadow_inherited {
                    self.shadow_inherited_name(&name, &item_cfg);
                }
                let target = ImportTarget {
                    path: vec![self.crate_ident.clone(), name.clone()],
                    absolute: true,
                    cfg: item_cfg.clone(),
                };
                push_unique_target(self.local_defs.entry(name).or_default(), target)?;
            }
            for binding in collect_item_use_bindings(std::iter::once(item)) {
                item_use_entries.push((binding, item_cfg.clone()));
            }
        }

        for (binding, item_cfg) in &item_use_entries {
            let expanded = {
                let parent = self.parent.as_deref();
                Self::expand_binding_prefixes(&self.crate_ident, parent, binding, item_cfg)?
            };
            match &binding.local_name {
                Some(local) => {
                    if !expanded.is_empty() {
                        if shadow_inherited {
                            self.shadow_inherited_name(local, item_cfg);
                        }
                        let slot = self.aliases.entry(local.clone()).or_default();
                        for target in expanded {
                            push_unique_target(slot, target)?;
                        }
                    }
                }
                None => {
                    if !binding.leading_colon
                        && !binding.path.is_empty()
                        && binding.path.iter().all(|seg| seg == "super")
                    {
                        self.inherit_super_glob_from(binding.path.len(), item_cfg)?;
                    } else {
                        for prefix in expanded {
                            push_unique_target(&mut self.globs, prefix)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "recursive include absorption threads package, source paths, cfg, shadowing mode, cycle guard, and alias collector"
    )]
    fn absorb_included_items(
        &mut self,
        pkg_dir: &Path,
        source_file: &Path,
        file_dir: &Path,
        inherited_cfg: &CfgExpr,
        items: &[syn::Item],
        shadow_inherited: bool,
        active_includes: &mut BTreeSet<PathBuf>,
        mut extra_type_aliases: Option<&mut Vec<(String, syn::Path, CfgExpr)>>,
    ) -> Result<(), String> {
        let mut absorbed_any = false;
        for item in items {
            let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
                continue;
            };
            let syn::Item::Macro(item_macro) = item else {
                continue;
            };
            let Some(inc_file) =
                resolve_include_macro_file_strict(&item_macro.mac, file_dir, pkg_dir, source_file)?
            else {
                continue;
            };
            let canonical = fs::canonicalize(&inc_file).unwrap_or_else(|_| inc_file.clone());
            if !active_includes.insert(canonical.clone()) {
                continue;
            }
            let step_result = (|| {
                let content = fs::read_to_string(&inc_file)
                    .map_err(|err| format!("failed to read `{}`: {err}", inc_file.display()))?;
                let parsed = syn::parse_file(&content)
                    .map_err(|err| format!("failed to parse `{}`: {err}", inc_file.display()))?;
                let Some(inc_cfg) = conjoin_attrs_cfg(&item_cfg, &parsed.attrs) else {
                    return Ok(());
                };
                self.collect_items(&inc_cfg, &parsed.items, shadow_inherited)?;
                if let Some(aliases_out) = extra_type_aliases.as_deref_mut() {
                    collect_type_alias_paths(&parsed.items, &inc_cfg, aliases_out);
                }
                absorbed_any = true;
                let inc_dir = inc_file.parent().unwrap_or_else(|| Path::new(""));
                self.absorb_included_items(
                    pkg_dir,
                    &inc_file,
                    inc_dir,
                    &inc_cfg,
                    &parsed.items,
                    shadow_inherited,
                    active_includes,
                    extra_type_aliases.as_deref_mut(),
                )
            })();
            active_includes.remove(&canonical);
            step_result?;
        }
        if absorbed_any {
            self.resolve_chained_aliases()?;
        }
        Ok(())
    }

    fn apply_replacements(
        target: &ImportTarget,
        skip_prefix: usize,
        disallowed_first: &str,
        replacements: &[ImportTarget],
        covered_cfg: &mut CfgExpr,
        out: &mut Vec<ImportTarget>,
    ) -> Result<(), String> {
        for replacement in replacements {
            if replacement.path.first().map(String::as_str) == Some(disallowed_first) {
                continue;
            }
            let combined_cfg = CfgExpr::and(target.cfg.clone(), replacement.cfg.clone());
            if combined_cfg.is_possibly_satisfiable() {
                let mut rebuilt = replacement.path.clone();
                rebuilt.extend(target.path.iter().skip(skip_prefix).cloned());
                push_unique_target(
                    out,
                    ImportTarget {
                        path: rebuilt,
                        absolute: replacement.absolute,
                        cfg: combined_cfg,
                    },
                )?;
                *covered_cfg = CfgExpr::or(covered_cfg.clone(), replacement.cfg.clone());
            }
        }
        Ok(())
    }

    fn expand_alias_target(
        target: &ImportTarget,
        snapshot: &BTreeMap<String, Vec<ImportTarget>>,
        local_defs: &BTreeMap<String, Vec<ImportTarget>>,
        super_glob_aliases: &BTreeMap<String, Vec<ImportTarget>>,
        out: &mut Vec<ImportTarget>,
    ) -> Result<(), String> {
        if target.absolute {
            return push_unique_target(out, target.clone());
        }
        if target.path.first().map(String::as_str) == Some("self") {
            let Some(second) = target.path.get(1) else {
                return push_unique_target(out, target.clone());
            };
            let mut covered = CfgExpr::False;
            if let Some(locals) = local_defs.get(second) {
                Self::apply_replacements(target, 2, "self", locals, &mut covered, out)?;
            }
            if let Some(replacements) = snapshot.get(second) {
                Self::apply_replacements(target, 2, "self", replacements, &mut covered, out)?;
            }
            let after_explicit = CfgExpr::and(target.cfg.clone(), covered.clone().negate());
            if after_explicit.is_possibly_satisfiable()
                && let Some(replacements) = super_glob_aliases.get(second)
            {
                let rem_target = ImportTarget {
                    path: target.path.clone(),
                    absolute: target.absolute,
                    cfg: after_explicit,
                };
                Self::apply_replacements(&rem_target, 2, "self", replacements, &mut covered, out)?;
            }
            let remainder = CfgExpr::and(target.cfg.clone(), covered.negate());
            if remainder.is_possibly_satisfiable() {
                push_unique_target(
                    out,
                    ImportTarget {
                        path: target.path.clone(),
                        absolute: target.absolute,
                        cfg: remainder,
                    },
                )?;
            }
            return Ok(());
        }
        if let Some(first) = target.path.first() {
            let mut covered = CfgExpr::False;
            if let Some(replacements) = snapshot.get(first) {
                Self::apply_replacements(target, 1, first, replacements, &mut covered, out)?;
            }
            if let Some(locals) = local_defs.get(first) {
                Self::apply_replacements(target, 1, first, locals, &mut covered, out)?;
            }
            let remainder = CfgExpr::and(target.cfg.clone(), covered.negate());
            if remainder.is_possibly_satisfiable() {
                push_unique_target(
                    out,
                    ImportTarget {
                        path: target.path.clone(),
                        absolute: target.absolute,
                        cfg: remainder,
                    },
                )?;
            }
            return Ok(());
        }
        push_unique_target(out, target.clone())
    }

    fn resolve_chained_aliases(&mut self) -> Result<(), String> {
        // Resolve chained module aliases (e.g. `use symbiote_runtime as rt; use rt::ClockPort;`).
        for _ in 0..8 {
            let snapshot = self.aliases.clone();
            let mut changed = false;
            for targets in self.aliases.values_mut() {
                let mut rebuilt_all = Vec::new();
                for target in targets.iter() {
                    Self::expand_alias_target(
                        target,
                        &snapshot,
                        &self.local_defs,
                        &self.super_glob_aliases,
                        &mut rebuilt_all,
                    )?;
                }
                if *targets != rebuilt_all {
                    *targets = rebuilt_all;
                    changed = true;
                }
            }
            let mut rebuilt_globs = Vec::new();
            for glob in &self.globs {
                Self::expand_alias_target(
                    glob,
                    &snapshot,
                    &self.local_defs,
                    &self.super_glob_aliases,
                    &mut rebuilt_globs,
                )?;
            }
            if self.globs != rebuilt_globs {
                self.globs = rebuilt_globs;
                changed = true;
            }
            if !changed {
                break;
            }
        }
        Ok(())
    }

    fn expand_binding_prefixes(
        crate_ident: &str,
        parent: Option<&Self>,
        binding: &SynUseBinding,
        item_cfg: &CfgExpr,
    ) -> Result<Vec<ImportTarget>, String> {
        if binding.path.is_empty() {
            return Ok(Vec::new());
        }
        if binding.leading_colon {
            return Ok(vec![ImportTarget {
                path: binding.path.clone(),
                absolute: true,
                cfg: item_cfg.clone(),
            }]);
        }
        let segs: Vec<&str> = binding.path.iter().map(String::as_str).collect();
        match segs.as_slice() {
            ["crate", rest @ ..] => {
                let mut out = Vec::with_capacity(1 + rest.len());
                out.push(crate_ident.to_owned());
                out.extend(rest.iter().map(|s| (*s).to_owned()));
                Ok(vec![ImportTarget { path: out, absolute: true, cfg: item_cfg.clone() }])
            }
            ["self", rest @ ..] => {
                if rest.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![ImportTarget {
                        path: binding.path.clone(),
                        absolute: false,
                        cfg: item_cfg.clone(),
                    }])
                }
            }
            ["super", rest @ ..] => {
                if let Some(parent_scope) = parent {
                    let tail: Vec<String> = rest.iter().map(|s| (*s).to_owned()).collect();
                    return Ok(parent_scope
                        .resolve_segments(&tail, item_cfg)?
                        .into_iter()
                        .map(|(path, cfg)| ImportTarget { path, absolute: true, cfg })
                        .collect());
                }
                if rest.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![ImportTarget {
                        path: rest.iter().map(|s| (*s).to_owned()).collect(),
                        absolute: false,
                        cfg: item_cfg.clone(),
                    }])
                }
            }
            _ => Ok(vec![ImportTarget {
                path: binding.path.clone(),
                absolute: false,
                cfg: item_cfg.clone(),
            }]),
        }
    }

    fn resolve_segments(
        &self,
        segs: &[String],
        query_cfg: &CfgExpr,
    ) -> Result<Vec<(Vec<String>, CfgExpr)>, String> {
        self.resolve_segments_in_scope(segs, query_cfg, true)
    }

    fn resolve_segments_in_scope(
        &self,
        segs: &[String],
        query_cfg: &CfgExpr,
        allow_extern_root: bool,
    ) -> Result<Vec<(Vec<String>, CfgExpr)>, String> {
        if !query_cfg.is_possibly_satisfiable() {
            return Ok(Vec::new());
        }
        let Some((first, tail)) = segs.split_first() else {
            return Ok(Vec::new());
        };
        if first == "crate" {
            let mut out = Vec::with_capacity(segs.len());
            out.push(self.crate_ident.clone());
            out.extend(tail.iter().cloned());
            return Ok(vec![(out, query_cfg.clone())]);
        }
        if first == "self" {
            return self.resolve_segments_in_scope(tail, query_cfg, false);
        }
        if first == "super" {
            if let Some(parent_scope) = &self.parent {
                return parent_scope.resolve_segments(tail, query_cfg);
            }
            return Ok(if tail.is_empty() {
                Vec::new()
            } else {
                vec![(tail.to_vec(), query_cfg.clone())]
            });
        }
        let mut candidates = Vec::new();
        let mut explicit_covered = CfgExpr::False;
        if let Some(alias_targets) = self.aliases.get(first) {
            for target in alias_targets {
                let combined = CfgExpr::and(query_cfg.clone(), target.cfg.clone());
                if combined.is_possibly_satisfiable() {
                    let mut rebuilt = target.path.clone();
                    rebuilt.extend(tail.iter().cloned());
                    push_unique_resolved(&mut candidates, rebuilt, combined)?;
                    explicit_covered = CfgExpr::or(explicit_covered, target.cfg.clone());
                }
            }
        }
        if let Some(local_targets) = self.local_defs.get(first) {
            for target in local_targets {
                let combined = CfgExpr::and(query_cfg.clone(), target.cfg.clone());
                if combined.is_possibly_satisfiable() {
                    let mut rebuilt = target.path.clone();
                    rebuilt.extend(tail.iter().cloned());
                    push_unique_resolved(&mut candidates, rebuilt, combined)?;
                    explicit_covered = CfgExpr::or(explicit_covered, target.cfg.clone());
                }
            }
        }
        let after_explicit = CfgExpr::and(query_cfg.clone(), explicit_covered.negate());
        if !after_explicit.is_possibly_satisfiable() {
            return Ok(candidates);
        }
        let mut super_covered = CfgExpr::False;
        if let Some(super_targets) = self.super_glob_aliases.get(first) {
            for target in super_targets {
                let combined = CfgExpr::and(after_explicit.clone(), target.cfg.clone());
                if combined.is_possibly_satisfiable() {
                    let mut rebuilt = target.path.clone();
                    rebuilt.extend(tail.iter().cloned());
                    push_unique_resolved(&mut candidates, rebuilt, combined)?;
                    super_covered = CfgExpr::or(super_covered, target.cfg.clone());
                }
            }
        }
        let after_super = CfgExpr::and(after_explicit, super_covered.negate());
        if !after_super.is_possibly_satisfiable() {
            return Ok(candidates);
        }
        if allow_extern_root && segs.len() >= 2 {
            push_unique_resolved(&mut candidates, segs.to_vec(), after_super.clone())?;
        }
        for glob in &self.globs {
            let combined = CfgExpr::and(after_super.clone(), glob.cfg.clone());
            if combined.is_possibly_satisfiable() {
                let mut candidate = glob.path.clone();
                candidate.extend(segs.iter().cloned());
                push_unique_resolved(&mut candidates, candidate, combined)?;
            }
        }
        Ok(candidates)
    }

    fn resolve_path(
        &self,
        path: &syn::Path,
        query_cfg: &CfgExpr,
    ) -> Result<Vec<(Vec<String>, CfgExpr)>, String> {
        if !query_cfg.is_possibly_satisfiable() {
            return Ok(Vec::new());
        }
        let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if segs.is_empty() {
            return Ok(Vec::new());
        }
        if path.leading_colon.is_some() {
            return Ok(vec![(segs, query_cfg.clone())]);
        }
        self.resolve_segments(&segs, query_cfg)
    }
}

fn collect_sim_implemented_ports(
    sim_dir: &Path,
    expected_port_paths: &BTreeMap<Vec<String>, (String, String)>,
) -> Result<BTreeSet<(String, String)>, String> {
    let mut implemented = BTreeSet::new();
    let mut active_stack = BTreeSet::new();
    for entry in collect_crate_entry_files(sim_dir)? {
        collect_sim_impls_in_file(
            sim_dir,
            &entry,
            true,
            None,
            &CfgExpr::True,
            expected_port_paths,
            &mut active_stack,
            &mut implemented,
        )?;
    }
    Ok(implemented)
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree traversal threads explicit file, path-attr, parent scope, cfg, and cycle-guard state"
)]
fn collect_sim_impls_in_file(
    sim_dir: &Path,
    file: &Path,
    is_root_or_path_attr: bool,
    parent_scope: Option<&ImportScope>,
    inherited_cfg: &CfgExpr,
    expected_port_paths: &BTreeMap<Vec<String>, (String, String)>,
    active_stack: &mut BTreeSet<PathBuf>,
    implemented: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let result = (|| {
        let content = fs::read_to_string(file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", file.display()))?;
        let Some(file_cfg) = conjoin_attrs_cfg_strict(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let file_dir = file.parent().unwrap_or_else(|| Path::new(""));
        let (path_attr_dir, submod_dir) =
            module_search_dirs_for_known_root(file, is_root_or_path_attr);
        let mut scope =
            ImportScope::from_items("symbiote_sim", parent_scope, false, &file_cfg, &parsed.items)?;
        let mut include_cycle = BTreeSet::from([canonical.clone()]);
        scope.absorb_included_items(
            sim_dir,
            file,
            file_dir,
            &file_cfg,
            &parsed.items,
            false,
            &mut include_cycle,
            None,
        )?;
        collect_sim_impls_in_items(
            sim_dir,
            file,
            file_dir,
            &path_attr_dir,
            &submod_dir,
            &file_cfg,
            &parsed.items,
            &scope,
            expected_port_paths,
            active_stack,
            implemented,
        )
    })();
    active_stack.remove(&canonical);
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree traversal threads explicit file/module directories, cfg, scope, and cycle-guard state"
)]
fn collect_sim_impls_in_items(
    sim_dir: &Path,
    source_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    inherited_cfg: &CfgExpr,
    items: &[syn::Item],
    scope: &ImportScope,
    expected_port_paths: &BTreeMap<Vec<String>, (String, String)>,
    active_stack: &mut BTreeSet<PathBuf>,
    implemented: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg_strict(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Impl(item_impl) => {
                if let Some((trait_path, _)) = &item_impl.trait_ {
                    for (candidate, effective_cfg) in scope.resolve_path(trait_path, &item_cfg)? {
                        if effective_cfg.is_definitely_satisfiable()
                            && let Some(key) = expected_port_paths.get(&candidate)
                        {
                            implemented.insert(key.clone());
                        }
                    }
                }
            }
            syn::Item::Mod(item_mod) => {
                collect_sim_impls_in_mod(
                    sim_dir,
                    source_file,
                    file_dir,
                    path_attr_dir,
                    submod_dir,
                    &item_cfg,
                    item_mod,
                    scope,
                    expected_port_paths,
                    active_stack,
                    implemented,
                )?;
            }
            syn::Item::Macro(item_macro) => {
                if let Some(inc_file) = resolve_include_macro_file_strict(
                    &item_macro.mac,
                    file_dir,
                    sim_dir,
                    source_file,
                )? {
                    collect_sim_impls_in_included_file(
                        sim_dir,
                        &inc_file,
                        &item_cfg,
                        scope,
                        expected_port_paths,
                        active_stack,
                        implemented,
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree traversal threads explicit file/module directories, cfg, scope, and cycle-guard state"
)]
fn collect_sim_impls_in_mod(
    sim_dir: &Path,
    source_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    item_cfg: &CfgExpr,
    item_mod: &syn::ItemMod,
    scope: &ImportScope,
    expected_port_paths: &BTreeMap<Vec<String>, (String, String)>,
    active_stack: &mut BTreeSet<PathBuf>,
    implemented: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    if let Some((_, mod_items)) = &item_mod.content {
        for (inner_dir, branch_cfg) in
            resolve_inline_mod_dirs(item_mod, path_attr_dir, submod_dir, source_file, item_cfg)?
        {
            if !branch_cfg.is_definitely_satisfiable() {
                continue;
            }
            let mut child_scope = ImportScope::from_items(
                "symbiote_sim",
                Some(scope),
                false,
                &branch_cfg,
                mod_items,
            )?;
            let mut include_cycle = BTreeSet::new();
            child_scope.absorb_included_items(
                sim_dir,
                source_file,
                file_dir,
                &branch_cfg,
                mod_items,
                false,
                &mut include_cycle,
                None,
            )?;
            collect_sim_impls_in_items(
                sim_dir,
                source_file,
                file_dir,
                &inner_dir,
                &inner_dir,
                &branch_cfg,
                mod_items,
                &child_scope,
                expected_port_paths,
                active_stack,
                implemented,
            )?;
        }
    } else {
        for (mod_file, is_path_attr, branch_cfg) in resolve_out_of_line_mod_files_all(
            item_mod,
            path_attr_dir,
            submod_dir,
            source_file,
            item_cfg,
        )? {
            if !branch_cfg.is_definitely_satisfiable() {
                continue;
            }
            collect_sim_impls_in_file(
                sim_dir,
                &mod_file,
                is_path_attr,
                Some(scope),
                &branch_cfg,
                expected_port_paths,
                active_stack,
                implemented,
            )?;
        }
    }
    Ok(())
}

fn collect_sim_impls_in_included_file(
    sim_dir: &Path,
    inc_file: &Path,
    inherited_cfg: &CfgExpr,
    scope: &ImportScope,
    expected_port_paths: &BTreeMap<Vec<String>, (String, String)>,
    active_stack: &mut BTreeSet<PathBuf>,
    implemented: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    let canonical = fs::canonicalize(inc_file).unwrap_or_else(|_| inc_file.to_path_buf());
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let inc_result = (|| {
        let content = fs::read_to_string(inc_file)
            .map_err(|err| format!("failed to read `{}`: {err}", inc_file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", inc_file.display()))?;
        let Some(inc_cfg) = conjoin_attrs_cfg_strict(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let inc_dir = inc_file.parent().unwrap_or_else(|| Path::new(""));
        collect_sim_impls_in_items(
            sim_dir,
            inc_file,
            inc_dir,
            inc_dir,
            inc_dir,
            &inc_cfg,
            &parsed.items,
            scope,
            expected_port_paths,
            active_stack,
            implemented,
        )
    })();
    active_stack.remove(&canonical);
    inc_result
}

/// Closed-manifest entry naming one concrete real-world port implementation
/// whose direct construction must remain confined to its defining file and
/// explicit composition roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConcreteRealWorldPort {
    crate_name: &'static str,
    type_name: &'static str,
    defining_file: &'static str,
}

/// Explicit per-file allowlist entry permitting direct construction of named
/// concrete real-world port implementations outside their defining file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompositionRootAllowance {
    rel_file: &'static str,
    allowed_ports: &'static [&'static str],
}

/// Closed list of concrete real-world port implementations across the workspace.
const CONCRETE_REAL_WORLD_PORTS: &[ConcreteRealWorldPort] = &[
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsCgroupV2Fs",
        defining_file: "crates/symbiote-adapter-cli/src/cgroup.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsManagedChild",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsProcessControl",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "StdProcessRunner",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "StdSpawnedProcess",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "ThreadedProcessHandle",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "ThreadedProcessSpawner",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "CurlHttpTransport",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "CurlSpawnedRequest",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "ThreadedHttpHandle",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "ThreadedHttpTransportSpawner",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "DurableContextStore",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileContextLog",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileEventLogStore",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "SessionPersistence",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "SystemClock",
        defining_file: "crates/symbiote-runtime/src/clock.rs",
    },
];

/// Explicit, shrinking-ratchet allowlist of non-defining files permitted to
/// directly construct specific concrete real-world port implementations.
///
/// Any non-allowlisted construction fails `cargo xtask verify`, and any stale
/// allowance whose file stops constructing that concrete port fails until pruned.
const COMPOSITION_ROOT_ALLOWLIST: &[CompositionRootAllowance] = &[
    // Top-level CLI composition root wiring production clock, process runner, and curl transport.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/lib.rs",
        allowed_ports: &["CurlHttpTransport", "StdProcessRunner", "SystemClock"],
    },
    // CLI `run-plan` composition-root boundary opening durable on-disk session persistence.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/plan_runner.rs",
        allowed_ports: &["SessionPersistence"],
    },
    // CLI `reconcile` composition-root boundary opening durable on-disk session persistence.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/reconcile.rs",
        allowed_ports: &["SessionPersistence"],
    },
    // CLI `status` composition-root boundary opening read-only durable session persistence.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/status.rs",
        allowed_ports: &["SessionPersistence"],
    },
    // `StdProcessRunner::new` default-clock convenience constructor (`with_clock` is injected).
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-cli/src/runner.rs",
        allowed_ports: &["SystemClock"],
    },
    // `CliWorkerPort::new` / `ConcurrentCliWorkerPort::{new,from_runner}` convenience constructors.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-cli/src/worker.rs",
        allowed_ports: &["SystemClock", "ThreadedProcessSpawner"],
    },
    // `OpenResponsesWorkerPort::new` / `ConcurrentOpenResponsesWorkerPort::{new,from_transport}`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-llm/src/worker.rs",
        allowed_ports: &["SystemClock", "ThreadedHttpTransportSpawner"],
    },
    // Dedicated real-adapter lifecycle and threaded-spawner parity harness in `symbiote-sim`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-sim/src/concurrent_adapter_chaos.rs",
        allowed_ports: &[
            "CurlHttpTransport",
            "StdProcessRunner",
            "ThreadedHttpTransportSpawner",
            "ThreadedProcessSpawner",
        ],
    },
    // Dedicated on-disk durability and crash-recovery parity harness in `symbiote-sim`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-sim/src/file_store_chaos.rs",
        allowed_ports: &["FileContextLog", "FileEventLogStore", "SessionPersistence"],
    },
    // Dedicated `ProcessControlPort` fault-injection harness driving `StdProcessRunner` with `SimProcessControlPort`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-sim/src/process_control_chaos.rs",
        allowed_ports: &["StdProcessRunner"],
    },
];

/// Enforce composition-root isolation for concrete real-world port
/// implementations across `crates/` and `apps/`.
pub(crate) fn check_composition_root_isolation(repo_root: &Path) -> Result<(), String> {
    check_composition_root_isolation_with(
        repo_root,
        CONCRETE_REAL_WORLD_PORTS,
        COMPOSITION_ROOT_ALLOWLIST,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssocCallKind {
    KnownConstructor,
    KnownNonConstructor,
    Unresolved,
}

#[derive(Debug, Clone)]
struct ConcretePortInfo {
    port: ConcreteRealWorldPort,
    constructors: BTreeSet<String>,
    non_constructors: BTreeSet<String>,
}

fn is_std_constructor_trait_path(path: &[String]) -> bool {
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    matches!(
        refs.as_slice(),
        ["core" | "std", "default", "Default"]
            | ["core" | "std", "convert", "From" | "TryFrom"]
            | ["core" | "std", "str", "FromStr"]
            | ["core" | "std", "prelude", .., "Default" | "From" | "TryFrom"]
    )
}

fn is_verified_std_non_constructor_trait_method(path: &[String], item_name: &str) -> bool {
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["core" | "std", "cmp", "PartialEq"] | ["core" | "std", "prelude", .., "PartialEq"] => {
            matches!(item_name, "eq" | "ne")
        }
        ["core" | "std", "cmp", "PartialOrd"] | ["core" | "std", "prelude", .., "PartialOrd"] => {
            matches!(item_name, "partial_cmp" | "lt" | "le" | "gt" | "ge")
        }
        ["core" | "std", "cmp", "Ord"] | ["core" | "std", "prelude", .., "Ord"] => {
            matches!(item_name, "cmp" | "max" | "min" | "clamp")
        }
        ["core" | "std", "hash", "Hash"] => matches!(item_name, "hash" | "hash_slice"),
        ["core" | "std" | "alloc", "fmt", "Debug" | "Display"] => item_name == "fmt",
        ["core" | "std", "clone", "Clone"] | ["core" | "std", "prelude", .., "Clone"] => {
            matches!(item_name, "clone" | "clone_from")
        }
        ["core" | "std", "ops", "Drop"] | ["core" | "std", "prelude", .., "Drop"] => {
            item_name == "drop"
        }
        _ => false,
    }
}

fn is_prelude_constructor_trait_name(name: &str) -> bool {
    matches!(name, "Default" | "From" | "TryFrom")
}

fn is_verified_prelude_non_constructor_trait_method(name: &str, item_name: &str) -> bool {
    match name {
        "PartialEq" => matches!(item_name, "eq" | "ne"),
        "PartialOrd" => matches!(item_name, "partial_cmp" | "lt" | "le" | "gt" | "ge"),
        "Ord" => matches!(item_name, "cmp" | "max" | "min" | "clamp"),
        "Clone" => matches!(item_name, "clone" | "clone_from"),
        "Drop" => item_name == "drop",
        _ => false,
    }
}

impl ConcretePortInfo {
    fn classify_assoc(&self, assoc_name: &str) -> AssocCallKind {
        if self.constructors.contains(assoc_name) {
            return AssocCallKind::KnownConstructor;
        }
        if self.non_constructors.contains(assoc_name) {
            return AssocCallKind::KnownNonConstructor;
        }
        AssocCallKind::Unresolved
    }

    fn classify_qualified_trait_item(
        &self,
        raw_trait_segs: &[String],
        resolved_traits: &[Vec<String>],
        item_name: &str,
    ) -> AssocCallKind {
        if !resolved_traits.is_empty() {
            if resolved_traits.iter().any(|path| is_std_constructor_trait_path(path)) {
                return AssocCallKind::KnownConstructor;
            }
            if resolved_traits
                .iter()
                .all(|path| is_verified_std_non_constructor_trait_method(path, item_name))
            {
                return AssocCallKind::KnownNonConstructor;
            }
        } else if let [single] = raw_trait_segs {
            if is_prelude_constructor_trait_name(single) {
                return AssocCallKind::KnownConstructor;
            }
            if is_verified_prelude_non_constructor_trait_method(single, item_name) {
                return AssocCallKind::KnownNonConstructor;
            }
        }
        self.classify_assoc(item_name)
    }

    fn is_constructing_assoc(&self, assoc_name: &str) -> bool {
        !matches!(self.classify_assoc(assoc_name), AssocCallKind::KnownNonConstructor)
    }

    fn is_constructing_qualified_trait_item(
        &self,
        raw_trait_segs: &[String],
        resolved_traits: &[Vec<String>],
        item_name: &str,
    ) -> bool {
        !matches!(
            self.classify_qualified_trait_item(raw_trait_segs, resolved_traits, item_name),
            AssocCallKind::KnownNonConstructor
        )
    }
}

struct ConcretePortCatalog {
    port_by_key: BTreeMap<(String, String), ConcretePortInfo>,
    public_paths: BTreeMap<Vec<String>, (String, String)>,
    internal_paths: BTreeMap<Vec<String>, (String, String)>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "export graph traversal threads repo root, package dir, file, module path, cfg, cycle guard, and concrete type targets"
)]
fn collect_concrete_port_exports_in_file(
    repo_root: &Path,
    pkg_dir: &Path,
    file: &Path,
    is_root_or_path_attr: bool,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    wanted_defs: &BTreeSet<(String, String)>,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    found_targets: &mut BTreeMap<(String, String), Vec<Vec<String>>>,
) -> Result<(), String> {
    let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let result = (|| {
        let content = fs::read_to_string(file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", file.display()))?;
        let Some(file_cfg) = conjoin_attrs_cfg(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let file_dir = file.parent().unwrap_or_else(|| Path::new(""));
        let (path_attr_dir, submod_dir) =
            module_search_dirs_for_known_root(file, is_root_or_path_attr);
        let rel_file = normalize_repo_rel_path(repo_root, file);
        collect_concrete_port_exports_in_items(
            repo_root,
            pkg_dir,
            file,
            &rel_file,
            file_dir,
            &path_attr_dir,
            &submod_dir,
            mod_path,
            &file_cfg,
            &parsed.items,
            wanted_defs,
            active_stack,
            reexports,
            found_targets,
        )
    })();
    active_stack.remove(&canonical);
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "export graph item traversal threads module path, dirs, cfg, cycle guard, and concrete type targets"
)]
fn collect_concrete_port_exports_in_items(
    repo_root: &Path,
    pkg_dir: &Path,
    source_file: &Path,
    rel_file: &str,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    items: &[syn::Item],
    wanted_defs: &BTreeSet<(String, String)>,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    found_targets: &mut BTreeMap<(String, String), Vec<Vec<String>>>,
) -> Result<(), String> {
    reexports.record_from_module_items(mod_path, items, inherited_cfg);
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Struct(syn::ItemStruct { ident, .. })
            | syn::Item::Enum(syn::ItemEnum { ident, .. }) => {
                let name = unraw_ident(ident);
                let key = (rel_file.to_owned(), name.clone());
                if wanted_defs.contains(&key) {
                    let mut target = mod_path.to_vec();
                    target.push(name);
                    let list = found_targets.entry(key).or_default();
                    if !list.contains(&target) {
                        list.push(target);
                    }
                }
            }
            syn::Item::Mod(item_mod) => {
                let mut child_mod_path = mod_path.to_vec();
                child_mod_path.push(unraw_ident(&item_mod.ident));
                if let Some((_, mod_items)) = &item_mod.content {
                    for (inner_dir, branch_cfg) in resolve_inline_mod_dirs(
                        item_mod,
                        path_attr_dir,
                        submod_dir,
                        source_file,
                        &item_cfg,
                    )? {
                        collect_concrete_port_exports_in_items(
                            repo_root,
                            pkg_dir,
                            source_file,
                            rel_file,
                            file_dir,
                            &inner_dir,
                            &inner_dir,
                            &child_mod_path,
                            &branch_cfg,
                            mod_items,
                            wanted_defs,
                            active_stack,
                            reexports,
                            found_targets,
                        )?;
                    }
                } else {
                    for (mod_file, is_path_attr, branch_cfg) in resolve_out_of_line_mod_files_all(
                        item_mod,
                        path_attr_dir,
                        submod_dir,
                        source_file,
                        &item_cfg,
                    )? {
                        collect_concrete_port_exports_in_file(
                            repo_root,
                            pkg_dir,
                            &mod_file,
                            is_path_attr,
                            &child_mod_path,
                            &branch_cfg,
                            wanted_defs,
                            active_stack,
                            reexports,
                            found_targets,
                        )?;
                    }
                }
            }
            syn::Item::Macro(item_macro) => {
                if let Some(inc_file) = resolve_include_macro_file_strict(
                    &item_macro.mac,
                    file_dir,
                    pkg_dir,
                    source_file,
                )? {
                    collect_concrete_port_exports_in_file(
                        repo_root,
                        pkg_dir,
                        &inc_file,
                        true,
                        mod_path,
                        &item_cfg,
                        wanted_defs,
                        active_stack,
                        reexports,
                        found_targets,
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn build_concrete_port_catalog(
    repo_root: &Path,
    all_packages: &[(String, PathBuf)],
    port_by_key: BTreeMap<(String, String), ConcretePortInfo>,
    ports_by_crate_name: &BTreeMap<&str, Vec<ConcreteRealWorldPort>>,
) -> Result<ConcretePortCatalog, String> {
    let mut public_paths: BTreeMap<Vec<String>, (String, String)> = BTreeMap::new();
    let mut internal_paths: BTreeMap<Vec<String>, (String, String)> = BTreeMap::new();
    for (pkg_name, pkg_dir) in all_packages {
        let Some(owned_ports) = ports_by_crate_name.get(pkg_name.as_str()) else {
            continue;
        };
        let crate_ident = pkg_name.replace('-', "_");
        let wanted_defs: BTreeSet<(String, String)> = owned_ports
            .iter()
            .map(|p| (p.defining_file.to_owned(), p.type_name.to_owned()))
            .collect();
        let mut reexports = CrateExportGraph::default();
        let mut found_targets: BTreeMap<(String, String), Vec<Vec<String>>> = BTreeMap::new();
        let mut active_stack = BTreeSet::new();
        for entry_file in collect_crate_entry_files(pkg_dir)? {
            collect_concrete_port_exports_in_file(
                repo_root,
                pkg_dir,
                &entry_file,
                true,
                &[],
                &CfgExpr::True,
                &wanted_defs,
                &mut active_stack,
                &mut reexports,
                &mut found_targets,
            )?;
        }
        for port in owned_ports {
            let key = (crate_ident.clone(), port.type_name.to_owned());
            let def_key = (port.defining_file.to_owned(), port.type_name.to_owned());
            if let Some(rel_targets) = found_targets.get(&def_key) {
                for rel_target in rel_targets {
                    for path in reexports.public_export_paths_for(&crate_ident, rel_target) {
                        public_paths.insert(path, key.clone());
                    }
                    for path in reexports.export_paths_for(&crate_ident, rel_target, true) {
                        internal_paths.insert(path, key.clone());
                    }
                }
            }
        }
    }
    Ok(ConcretePortCatalog { port_by_key, public_paths, internal_paths })
}

fn check_composition_root_isolation_with(
    repo_root: &Path,
    concrete_ports: &[ConcreteRealWorldPort],
    allowlist: &[CompositionRootAllowance],
) -> Result<(), String> {
    let mut port_by_key: BTreeMap<(String, String), ConcretePortInfo> = BTreeMap::new();
    let mut known_type_names: BTreeSet<&str> = BTreeSet::new();
    let mut ports_by_crate_name: BTreeMap<&str, Vec<ConcreteRealWorldPort>> = BTreeMap::new();
    for &entry in concrete_ports {
        let key = (entry.crate_name.replace('-', "_"), entry.type_name.to_owned());
        if port_by_key.contains_key(&key) {
            return Err(format!(
                "duplicate `CONCRETE_REAL_WORLD_PORTS` entry `{}::{}`",
                entry.crate_name, entry.type_name
            ));
        }
        let info = verify_concrete_port_definition_exists(repo_root, entry)?;
        port_by_key.insert(key, info);
        known_type_names.insert(entry.type_name);
        ports_by_crate_name.entry(entry.crate_name).or_default().push(entry);
    }

    let mut allowed_pairs: BTreeSet<(&str, &str)> = BTreeSet::new();
    for entry in allowlist {
        for &port_name in entry.allowed_ports {
            if !known_type_names.contains(port_name) {
                return Err(format!(
                    "`COMPOSITION_ROOT_ALLOWLIST` for `{}` references unknown concrete port `{port_name}`",
                    entry.rel_file
                ));
            }
            if !allowed_pairs.insert((entry.rel_file, port_name)) {
                return Err(format!(
                    "duplicate `COMPOSITION_ROOT_ALLOWLIST` entry `({:?}, {:?})`",
                    entry.rel_file, port_name
                ));
            }
        }
    }

    let mut all_packages: Vec<(String, PathBuf)> = Vec::new();
    for root in ["crates", "apps"] {
        all_packages.extend(discover_package_dirs(&repo_root.join(root))?);
    }
    let catalog =
        build_concrete_port_catalog(repo_root, &all_packages, port_by_key, &ports_by_crate_name)?;

    let mut observed_allowances: BTreeSet<(String, String)> = BTreeSet::new();
    for (pkg_name, pkg_dir) in &all_packages {
        let crate_ident = pkg_name.replace('-', "_");
        let mut active_stack = BTreeSet::new();
        for entry in collect_crate_entry_files(pkg_dir)? {
            let rel_file = normalize_repo_rel_path(repo_root, &entry);
            scan_file_for_concrete_ports(
                repo_root,
                pkg_dir,
                &crate_ident,
                &entry,
                &rel_file,
                true,
                None,
                &CfgExpr::True,
                &catalog,
                &allowed_pairs,
                &mut active_stack,
                &mut observed_allowances,
            )?;
        }
    }

    for (rel_file, port_name) in &allowed_pairs {
        if !observed_allowances.contains(&((*rel_file).to_owned(), (*port_name).to_owned())) {
            return Err(format!(
                "stale `COMPOSITION_ROOT_ALLOWLIST` entry: `{rel_file}` no longer directly constructs `{port_name}`"
            ));
        }
    }

    Ok(())
}

fn normalize_repo_rel_path(repo_root: &Path, file: &Path) -> String {
    file.strip_prefix(repo_root).unwrap_or(file).to_string_lossy().replace('\\', "/")
}

fn verify_concrete_port_definition_exists(
    repo_root: &Path,
    entry: ConcreteRealWorldPort,
) -> Result<ConcretePortInfo, String> {
    let full_path = repo_root.join(entry.defining_file);
    let content = fs::read_to_string(&full_path).map_err(|err| {
        format!(
            "concrete port `{}::{}` defining file `{}` unreadable: {err}",
            entry.crate_name, entry.type_name, entry.defining_file
        )
    })?;
    let parsed = syn::parse_file(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", full_path.display()))?;
    if !items_define_type(&parsed.items, entry.type_name) {
        return Err(format!(
            "stale `CONCRETE_REAL_WORLD_PORTS` entry: `{}` does not define `{}`",
            entry.defining_file, entry.type_name
        ));
    }
    let mut constructors = BTreeSet::new();
    let mut non_constructors = BTreeSet::new();
    let self_aliases = SelfAliasTable::from_items(&parsed.items, entry.type_name, &CfgExpr::True);
    collect_type_associated_api(
        &parsed.items,
        &[],
        entry.type_name,
        &self_aliases,
        &CfgExpr::True,
        &mut constructors,
        &mut non_constructors,
    );
    for std_ctor in ["from", "try_from", "from_str"] {
        if !non_constructors.contains(std_ctor) {
            constructors.insert(std_ctor.to_owned());
        }
    }
    Ok(ConcretePortInfo { port: entry, constructors, non_constructors })
}

fn record_derived_trait_methods(
    trait_name: &str,
    constructors: &mut BTreeSet<String>,
    non_constructors: &mut BTreeSet<String>,
) {
    match trait_name {
        "Default" => {
            constructors.insert("default".to_owned());
        }
        "PartialEq" => {
            for name in ["eq", "ne"] {
                non_constructors.insert(name.to_owned());
            }
        }
        "PartialOrd" => {
            for name in ["partial_cmp", "lt", "le", "gt", "ge"] {
                non_constructors.insert(name.to_owned());
            }
        }
        "Ord" => {
            for name in ["cmp", "max", "min", "clamp"] {
                non_constructors.insert(name.to_owned());
            }
        }
        "Hash" => {
            for name in ["hash", "hash_slice"] {
                non_constructors.insert(name.to_owned());
            }
        }
        "Debug" => {
            non_constructors.insert("fmt".to_owned());
        }
        "Clone" => {
            for name in ["clone", "clone_from"] {
                non_constructors.insert(name.to_owned());
            }
        }
        _ => {}
    }
}

fn collect_derived_trait_api_from_meta(
    meta: &syn::Meta,
    inherited_cfg: &CfgExpr,
    constructors: &mut BTreeSet<String>,
    non_constructors: &mut BTreeSet<String>,
) {
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let syn::Meta::List(list) = meta else {
        return;
    };
    if matches!(seg_refs.as_slice(), ["derive"] | ["core" | "std", "derive"]) {
        let parser = syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated;
        if let Ok(paths) = syn::parse::Parser::parse2(parser, list.tokens.clone()) {
            for path in paths {
                if let Some(last) = path.segments.last() {
                    record_derived_trait_methods(
                        &unraw_ident(&last.ident),
                        constructors,
                        non_constructors,
                    );
                }
            }
        }
        return;
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let Some((pred, metas)) = parse_cfg_attr_args(list.tokens.clone())
    {
        let combined = CfgExpr::and(inherited_cfg.clone(), pred);
        if combined.is_possibly_satisfiable() {
            for nested in &metas {
                collect_derived_trait_api_from_meta(
                    nested,
                    &combined,
                    constructors,
                    non_constructors,
                );
            }
        }
    }
}

#[derive(Debug, Default)]
struct SelfAliasTable {
    alias_paths: BTreeSet<Vec<String>>,
    mod_uses: BTreeMap<Vec<String>, Vec<SynUseBinding>>,
}

impl SelfAliasTable {
    fn normalize_rel_path(mod_path: &[String], segs: &[String]) -> Option<Vec<String>> {
        let first = segs.first().map(String::as_str)?;
        match first {
            "self" => {
                let mut out = mod_path.to_vec();
                out.extend(segs[1..].iter().cloned());
                Some(out)
            }
            "super" => {
                let super_count = segs.iter().take_while(|seg| seg.as_str() == "super").count();
                if super_count > mod_path.len() {
                    return None;
                }
                let mut out = mod_path[..mod_path.len() - super_count].to_vec();
                out.extend(segs[super_count..].iter().cloned());
                Some(out)
            }
            "crate" => Some(segs[1..].to_vec()),
            _ => {
                let mut out = mod_path.to_vec();
                out.extend(segs.iter().cloned());
                Some(out)
            }
        }
    }

    fn resolve_path_candidates(&self, mod_path: &[String], path: &syn::Path) -> Vec<Vec<String>> {
        let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if segs.is_empty() {
            return Vec::new();
        }
        if path.leading_colon.is_some() {
            return vec![segs];
        }
        let mut out = Vec::new();
        if let Some(direct) = Self::normalize_rel_path(mod_path, &segs) {
            out.push(direct);
        }
        if let Some((first, tail)) = segs.split_first()
            && let Some(bindings) = self.mod_uses.get(mod_path)
        {
            for binding in bindings {
                if binding.leading_colon || binding.path.is_empty() {
                    continue;
                }
                match &binding.local_name {
                    Some(local) if local == first => {
                        let mut expanded = binding.path.clone();
                        expanded.extend(tail.iter().cloned());
                        if let Some(norm) = Self::normalize_rel_path(mod_path, &expanded)
                            && !out.contains(&norm)
                        {
                            out.push(norm);
                        }
                    }
                    None => {
                        let mut expanded = binding.path.clone();
                        expanded.extend(segs.iter().cloned());
                        if let Some(norm) = Self::normalize_rel_path(mod_path, &expanded)
                            && !out.contains(&norm)
                        {
                            out.push(norm);
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    fn collect_decl_items<'a>(
        items: &'a [syn::Item],
        mod_path: &[String],
        inherited_cfg: &CfgExpr,
        mod_uses: &mut BTreeMap<Vec<String>, Vec<SynUseBinding>>,
        all_types: &mut Vec<(Vec<String>, String, &'a syn::Type)>,
    ) {
        for item in items {
            let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
                continue;
            };
            match item {
                syn::Item::Type(t) => {
                    all_types.push((mod_path.to_vec(), unraw_ident(&t.ident), t.ty.as_ref()));
                }
                syn::Item::Use(_) => {
                    let bindings = collect_item_use_bindings(std::iter::once(item));
                    mod_uses.entry(mod_path.to_vec()).or_default().extend(bindings);
                }
                syn::Item::Mod(m) => {
                    if let Some((_, mod_items)) = &m.content {
                        let mut child_mod_path = mod_path.to_vec();
                        child_mod_path.push(unraw_ident(&m.ident));
                        Self::collect_decl_items(
                            mod_items,
                            &child_mod_path,
                            &item_cfg,
                            mod_uses,
                            all_types,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn from_items(items: &[syn::Item], type_name: &str, inherited_cfg: &CfgExpr) -> Self {
        let mut table = Self::default();
        let mut all_types = Vec::new();
        Self::collect_decl_items(items, &[], inherited_cfg, &mut table.mod_uses, &mut all_types);
        if all_types.is_empty() {
            return table;
        }
        let max_iters = (all_types.len() + 2).max(8);
        for _ in 0..max_iters {
            let mut changed = false;
            for (mod_path, alias_name, rhs_ty) in &all_types {
                let mut full_alias = mod_path.clone();
                full_alias.push(alias_name.clone());
                if !table.alias_paths.contains(&full_alias)
                    && type_mentions_self_or_name(rhs_ty, mod_path, type_name, &table)
                {
                    table.alias_paths.insert(full_alias);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        table
    }
}

struct TypeMentionsSelfOrName<'a> {
    mod_path: &'a [String],
    type_name: &'a str,
    self_aliases: &'a SelfAliasTable,
    found: bool,
}

impl<'ast> syn::visit::Visit<'ast> for TypeMentionsSelfOrName<'_> {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        if self.found {
            return;
        }
        if let Some(last) = path.segments.last() {
            let ident = unraw_ident(&last.ident);
            if ident == "Self" || ident == self.type_name {
                self.found = true;
                return;
            }
        }
        for candidate in self.self_aliases.resolve_path_candidates(self.mod_path, path) {
            if self.self_aliases.alias_paths.contains(&candidate)
                || candidate.last().map(String::as_str) == Some(self.type_name)
            {
                self.found = true;
                return;
            }
        }
        syn::visit::visit_path(self, path);
    }
}

fn type_mentions_self_or_name(
    ty: &syn::Type,
    mod_path: &[String],
    type_name: &str,
    self_aliases: &SelfAliasTable,
) -> bool {
    let mut visitor = TypeMentionsSelfOrName { mod_path, type_name, self_aliases, found: false };
    syn::visit::Visit::visit_type(&mut visitor, ty);
    visitor.found
}

fn impl_targets_type_name(
    self_ty: &syn::Type,
    mod_path: &[String],
    type_name: &str,
    self_aliases: &SelfAliasTable,
) -> bool {
    match self_ty {
        syn::Type::Path(tp) if tp.qself.is_none() => {
            if tp.path.segments.last().is_some_and(|seg| unraw_ident(&seg.ident) == type_name) {
                return true;
            }
            self_aliases
                .resolve_path_candidates(mod_path, &tp.path)
                .into_iter()
                .any(|cand| self_aliases.alias_paths.contains(&cand))
        }
        _ => false,
    }
}

fn collect_type_associated_api(
    items: &[syn::Item],
    mod_path: &[String],
    type_name: &str,
    self_aliases: &SelfAliasTable,
    inherited_cfg: &CfgExpr,
    constructors: &mut BTreeSet<String>,
    non_constructors: &mut BTreeSet<String>,
) {
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Struct(s) if unraw_ident(&s.ident) == type_name => {
                for attr in &s.attrs {
                    collect_derived_trait_api_from_meta(
                        &attr.meta,
                        &item_cfg,
                        constructors,
                        non_constructors,
                    );
                }
            }
            syn::Item::Enum(e) if unraw_ident(&e.ident) == type_name => {
                for attr in &e.attrs {
                    collect_derived_trait_api_from_meta(
                        &attr.meta,
                        &item_cfg,
                        constructors,
                        non_constructors,
                    );
                }
            }
            syn::Item::Impl(item_impl)
                if impl_targets_type_name(
                    &item_impl.self_ty,
                    mod_path,
                    type_name,
                    self_aliases,
                ) =>
            {
                for impl_item in &item_impl.items {
                    match impl_item {
                        syn::ImplItem::Fn(method)
                            if conjoin_attrs_cfg(&item_cfg, &method.attrs).is_some() =>
                        {
                            let name = unraw_ident(&method.sig.ident);
                            let has_receiver = method
                                .sig
                                .inputs
                                .iter()
                                .any(|arg| matches!(arg, syn::FnArg::Receiver(_)));
                            let returns_self = match &method.sig.output {
                                syn::ReturnType::Default => false,
                                syn::ReturnType::Type(_, ret_ty) => type_mentions_self_or_name(
                                    ret_ty,
                                    mod_path,
                                    type_name,
                                    self_aliases,
                                ),
                            };
                            if !has_receiver && returns_self {
                                constructors.insert(name);
                            } else {
                                non_constructors.insert(name);
                            }
                        }
                        syn::ImplItem::Const(c)
                            if conjoin_attrs_cfg(&item_cfg, &c.attrs).is_some() =>
                        {
                            let name = unraw_ident(&c.ident);
                            if type_mentions_self_or_name(&c.ty, mod_path, type_name, self_aliases)
                            {
                                constructors.insert(name);
                            } else {
                                non_constructors.insert(name);
                            }
                        }
                        _ => {}
                    }
                }
            }
            syn::Item::Mod(m) => {
                if let Some((_, mod_items)) = &m.content {
                    let mut child_mod_path = mod_path.to_vec();
                    child_mod_path.push(unraw_ident(&m.ident));
                    collect_type_associated_api(
                        mod_items,
                        &child_mod_path,
                        type_name,
                        self_aliases,
                        &item_cfg,
                        constructors,
                        non_constructors,
                    );
                }
            }
            _ => {}
        }
    }
}

fn items_define_type(items: &[syn::Item], type_name: &str) -> bool {
    for item in items {
        if item_is_cfg_test(item) {
            continue;
        }
        match item {
            syn::Item::Struct(s) if unraw_ident(&s.ident) == type_name => return true,
            syn::Item::Enum(e) if unraw_ident(&e.ident) == type_name => return true,
            syn::Item::Mod(m) => {
                if let Some((_, mod_items)) = &m.content
                    && items_define_type(mod_items, type_name)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn collect_type_alias_paths(
    items: &[syn::Item],
    inherited_cfg: &CfgExpr,
    out: &mut Vec<(String, syn::Path, CfgExpr)>,
) {
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        if let syn::Item::Type(item_type) = item
            && let syn::Type::Path(type_path) = item_type.ty.as_ref()
            && type_path.qself.is_none()
        {
            out.push((unraw_ident(&item_type.ident), type_path.path.clone(), item_cfg));
        }
    }
}

fn extend_scope_with_type_aliases(
    scope: &mut ImportScope,
    items: &[syn::Item],
    extra_aliases: &[(String, syn::Path, CfgExpr)],
    inherited_cfg: &CfgExpr,
) -> Result<(), String> {
    let mut type_aliases: Vec<(String, syn::Path, CfgExpr)> = Vec::new();
    collect_type_alias_paths(items, inherited_cfg, &mut type_aliases);
    type_aliases.extend(extra_aliases.iter().cloned());
    if type_aliases.is_empty() {
        return Ok(());
    }
    let max_iters = (type_aliases.len() + 2).max(8);
    for _ in 0..max_iters {
        let mut changed = false;
        for (alias, rhs_path, alias_cfg) in &type_aliases {
            let mut candidates = Vec::new();
            for (resolved, effective_cfg) in scope.resolve_path(rhs_path, alias_cfg)? {
                let is_self_local = resolved.len() == 2
                    && resolved[0] == scope.crate_ident
                    && resolved[1] == *alias;
                if !is_self_local {
                    push_unique_target(
                        &mut candidates,
                        ImportTarget { path: resolved, absolute: true, cfg: effective_cfg },
                    )?;
                }
            }
            if !candidates.is_empty() {
                let slot = scope.aliases.entry(alias.clone()).or_default();
                let before = slot.clone();
                for cand in candidates {
                    push_unique_target(slot, cand)?;
                }
                if *slot != before {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "AST scan threads explicit repository, package, scope, cfg, and allowlist state without hidden globals"
)]
fn scan_file_for_concrete_ports(
    repo_root: &Path,
    pkg_dir: &Path,
    crate_ident: &str,
    file: &Path,
    rel_file: &str,
    is_root_or_path_attr: bool,
    parent_scope: Option<&ImportScope>,
    inherited_cfg: &CfgExpr,
    catalog: &ConcretePortCatalog,
    allowed_pairs: &BTreeSet<(&str, &str)>,
    active_stack: &mut BTreeSet<PathBuf>,
    observed_allowances: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let result = (|| {
        let content = fs::read_to_string(file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", file.display()))?;
        let Some(file_cfg) = conjoin_attrs_cfg(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let file_dir = file.parent().unwrap_or_else(|| Path::new(""));
        let (path_attr_dir, submod_dir) =
            module_search_dirs_for_known_root(file, is_root_or_path_attr);
        let mut scope =
            ImportScope::from_items(crate_ident, parent_scope, false, &file_cfg, &parsed.items)?;
        let mut extra_aliases = Vec::new();
        let mut include_cycle = BTreeSet::from([canonical.clone()]);
        scope.absorb_included_items(
            pkg_dir,
            file,
            file_dir,
            &file_cfg,
            &parsed.items,
            false,
            &mut include_cycle,
            Some(&mut extra_aliases),
        )?;
        extend_scope_with_type_aliases(&mut scope, &parsed.items, &extra_aliases, &file_cfg)?;
        let mut ctx = ConcretePortScanCtx {
            repo_root,
            pkg_dir,
            source_file: file,
            file_dir,
            path_attr_dir: &path_attr_dir,
            submod_dir: &submod_dir,
            crate_ident,
            rel_file,
            catalog,
            allowed_pairs,
            active_stack,
            observed_allowances,
            violation: None,
        };
        scan_items_for_concrete_ports(&parsed.items, &scope, None, &file_cfg, &mut ctx)?;
        if let Some(err) = ctx.violation {
            return Err(err);
        }
        Ok(())
    })();
    active_stack.remove(&canonical);
    result
}

struct ConcretePortScanCtx<'a> {
    repo_root: &'a Path,
    pkg_dir: &'a Path,
    source_file: &'a Path,
    file_dir: &'a Path,
    path_attr_dir: &'a Path,
    submod_dir: &'a Path,
    crate_ident: &'a str,
    rel_file: &'a str,
    catalog: &'a ConcretePortCatalog,
    allowed_pairs: &'a BTreeSet<(&'a str, &'a str)>,
    active_stack: &'a mut BTreeSet<PathBuf>,
    observed_allowances: &'a mut BTreeSet<(String, String)>,
    violation: Option<String>,
}

impl ConcretePortScanCtx<'_> {
    fn record_match(&mut self, matched: ConcreteRealWorldPort, line: usize) {
        if self.violation.is_some() {
            return;
        }
        if self.rel_file == matched.defining_file {
            return;
        }
        if self.allowed_pairs.contains(&(self.rel_file, matched.type_name)) {
            self.observed_allowances
                .insert((self.rel_file.to_owned(), matched.type_name.to_owned()));
            return;
        }
        self.violation = Some(format!(
            "composition-root violation in `{}:{line}`: direct construction of concrete real-world port `{}::{}` is forbidden outside `{}` and explicit composition roots",
            self.rel_file, matched.crate_name, matched.type_name, matched.defining_file
        ));
    }

    fn match_resolved_type(&self, resolved: &[String]) -> Option<&ConcretePortInfo> {
        if let Some(key) = self.catalog.public_paths.get(resolved) {
            return self.catalog.port_by_key.get(key);
        }
        if resolved.first().map(String::as_str) == Some(self.crate_ident)
            && let Some(key) = self.catalog.internal_paths.get(resolved)
        {
            return self.catalog.port_by_key.get(key);
        }
        None
    }

    fn info_for_port(&self, port: ConcreteRealWorldPort) -> Option<&ConcretePortInfo> {
        self.catalog
            .port_by_key
            .get(&(port.crate_name.replace('-', "_"), port.type_name.to_owned()))
    }

    fn match_expr_path(
        &self,
        path: &syn::Path,
        scope: &ImportScope,
        self_port: Option<ConcreteRealWorldPort>,
        query_cfg: &CfgExpr,
    ) -> Result<Option<ConcreteRealWorldPort>, String> {
        let raw_segs: Vec<String> =
            path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if path.leading_colon.is_none()
            && raw_segs.first().is_some_and(|s| s == "Self")
            && let Some(port) = self_port
        {
            if raw_segs.len() == 1 {
                return Ok(Some(port));
            }
            if let Some(assoc) = raw_segs.last()
                && self.info_for_port(port).is_none_or(|info| info.is_constructing_assoc(assoc))
            {
                return Ok(Some(port));
            }
            return Ok(None);
        }
        for (candidate, _) in scope.resolve_path(path, query_cfg)? {
            if let Some(info) = self.match_resolved_type(&candidate) {
                return Ok(Some(info.port));
            }
            // Associated function/const call: `ConcretePort::new` or `crate::mod::ConcretePort::open`.
            if candidate.len() >= 3
                && let Some(assoc) = candidate.last()
                && let Some(info) = self.match_resolved_type(&candidate[..candidate.len() - 1])
                && info.is_constructing_assoc(assoc)
            {
                return Ok(Some(info.port));
            }
        }
        Ok(None)
    }

    fn match_type_path(
        &self,
        path: &syn::Path,
        scope: &ImportScope,
        self_port: Option<ConcreteRealWorldPort>,
        query_cfg: &CfgExpr,
    ) -> Result<Option<ConcreteRealWorldPort>, String> {
        let raw_segs: Vec<String> =
            path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if path.leading_colon.is_none()
            && raw_segs.as_slice() == ["Self"]
            && let Some(port) = self_port
        {
            return Ok(Some(port));
        }
        for (candidate, _) in scope.resolve_path(path, query_cfg)? {
            if let Some(info) = self.match_resolved_type(&candidate) {
                return Ok(Some(info.port));
            }
        }
        Ok(None)
    }
}

fn scan_items_for_concrete_ports(
    items: &[syn::Item],
    scope: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    inherited_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    for item in items {
        if ctx.violation.is_some() {
            return Ok(());
        }
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Fn(item_fn) => {
                scan_block_for_concrete_ports(&item_fn.block, scope, self_port, &item_cfg, ctx)?;
            }
            syn::Item::Const(item_const) => {
                scan_expr_for_concrete_ports(&item_const.expr, scope, self_port, &item_cfg, ctx)?;
            }
            syn::Item::Static(item_static) => {
                scan_expr_for_concrete_ports(&item_static.expr, scope, self_port, &item_cfg, ctx)?;
            }
            syn::Item::Impl(item_impl) => {
                scan_impl_items_for_concrete_ports(item_impl, scope, self_port, &item_cfg, ctx)?;
            }
            syn::Item::Trait(item_trait) => {
                scan_trait_items_for_concrete_ports(item_trait, scope, self_port, &item_cfg, ctx)?;
            }
            syn::Item::Mod(item_mod) => {
                scan_mod_for_concrete_ports(item_mod, scope, &item_cfg, ctx)?;
            }
            syn::Item::Macro(item_macro) => {
                scan_macro_for_concrete_ports(&item_macro.mac, scope, self_port, &item_cfg, ctx)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn scan_impl_items_for_concrete_ports(
    item_impl: &syn::ItemImpl,
    scope: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    item_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    let impl_self_port = match item_impl.self_ty.as_ref() {
        syn::Type::Path(tp) if tp.qself.is_none() => {
            ctx.match_type_path(&tp.path, scope, self_port, item_cfg)?
        }
        _ => None,
    };
    for impl_item in &item_impl.items {
        if ctx.violation.is_some() {
            return Ok(());
        }
        match impl_item {
            syn::ImplItem::Fn(method) => {
                if let Some(method_cfg) = conjoin_attrs_cfg(item_cfg, &method.attrs) {
                    scan_block_for_concrete_ports(
                        &method.block,
                        scope,
                        impl_self_port,
                        &method_cfg,
                        ctx,
                    )?;
                }
            }
            syn::ImplItem::Const(c) => {
                if let Some(const_cfg) = conjoin_attrs_cfg(item_cfg, &c.attrs) {
                    scan_expr_for_concrete_ports(&c.expr, scope, impl_self_port, &const_cfg, ctx)?;
                }
            }
            syn::ImplItem::Macro(m) => {
                if let Some(mac_cfg) = conjoin_attrs_cfg(item_cfg, &m.attrs) {
                    scan_macro_for_concrete_ports(&m.mac, scope, impl_self_port, &mac_cfg, ctx)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn scan_trait_items_for_concrete_ports(
    item_trait: &syn::ItemTrait,
    scope: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    item_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    for trait_item in &item_trait.items {
        if ctx.violation.is_some() {
            return Ok(());
        }
        match trait_item {
            syn::TraitItem::Fn(method) => {
                if let Some(body) = &method.default
                    && let Some(method_cfg) = conjoin_attrs_cfg(item_cfg, &method.attrs)
                {
                    scan_block_for_concrete_ports(body, scope, self_port, &method_cfg, ctx)?;
                }
            }
            syn::TraitItem::Const(c) => {
                if let Some((_, expr)) = &c.default
                    && let Some(const_cfg) = conjoin_attrs_cfg(item_cfg, &c.attrs)
                {
                    scan_expr_for_concrete_ports(expr, scope, self_port, &const_cfg, ctx)?;
                }
            }
            syn::TraitItem::Macro(m) => {
                if let Some(mac_cfg) = conjoin_attrs_cfg(item_cfg, &m.attrs) {
                    scan_macro_for_concrete_ports(&m.mac, scope, self_port, &mac_cfg, ctx)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn scan_mod_for_concrete_ports(
    item_mod: &syn::ItemMod,
    scope: &ImportScope,
    mod_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    if let Some((_, mod_items)) = &item_mod.content {
        for (inner_dir, branch_cfg) in resolve_inline_mod_dirs(
            item_mod,
            ctx.path_attr_dir,
            ctx.submod_dir,
            ctx.source_file,
            mod_cfg,
        )? {
            let mut child_scope = ImportScope::from_items(
                ctx.crate_ident,
                Some(scope),
                false,
                &branch_cfg,
                mod_items,
            )?;
            let mut extra_aliases = Vec::new();
            let mut include_cycle = BTreeSet::new();
            child_scope.absorb_included_items(
                ctx.pkg_dir,
                ctx.source_file,
                ctx.file_dir,
                &branch_cfg,
                mod_items,
                false,
                &mut include_cycle,
                Some(&mut extra_aliases),
            )?;
            extend_scope_with_type_aliases(
                &mut child_scope,
                mod_items,
                &extra_aliases,
                &branch_cfg,
            )?;
            let mut child_ctx = ConcretePortScanCtx {
                repo_root: ctx.repo_root,
                pkg_dir: ctx.pkg_dir,
                source_file: ctx.source_file,
                file_dir: ctx.file_dir,
                path_attr_dir: &inner_dir,
                submod_dir: &inner_dir,
                crate_ident: ctx.crate_ident,
                rel_file: ctx.rel_file,
                catalog: ctx.catalog,
                allowed_pairs: ctx.allowed_pairs,
                active_stack: ctx.active_stack,
                observed_allowances: ctx.observed_allowances,
                violation: None,
            };
            scan_items_for_concrete_ports(
                mod_items,
                &child_scope,
                None,
                &branch_cfg,
                &mut child_ctx,
            )?;
            if let Some(err) = child_ctx.violation {
                ctx.violation = Some(err);
                break;
            }
        }
        return Ok(());
    }
    for (mod_file, is_path_attr, branch_cfg) in resolve_out_of_line_mod_files_all(
        item_mod,
        ctx.path_attr_dir,
        ctx.submod_dir,
        ctx.source_file,
        mod_cfg,
    )? {
        let mod_rel = normalize_repo_rel_path(ctx.repo_root, &mod_file);
        scan_file_for_concrete_ports(
            ctx.repo_root,
            ctx.pkg_dir,
            ctx.crate_ident,
            &mod_file,
            &mod_rel,
            is_path_attr,
            Some(scope),
            &branch_cfg,
            ctx.catalog,
            ctx.allowed_pairs,
            ctx.active_stack,
            ctx.observed_allowances,
        )?;
    }
    Ok(())
}

fn scan_block_for_concrete_ports(
    block: &syn::Block,
    enclosing: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    inherited_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    let local_items: Vec<syn::Item> = block
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            syn::Stmt::Item(item)
                if conjoin_attrs_cfg(inherited_cfg, item_attrs(item)).is_some() =>
            {
                Some(item.clone())
            }
            _ => None,
        })
        .collect();
    let local_scope = if local_items.is_empty() {
        None
    } else {
        let mut s = ImportScope::from_items(
            ctx.crate_ident,
            Some(enclosing),
            true,
            inherited_cfg,
            &local_items,
        )?;
        let mut extra_aliases = Vec::new();
        let mut include_cycle = BTreeSet::new();
        s.absorb_included_items(
            ctx.pkg_dir,
            ctx.source_file,
            ctx.file_dir,
            inherited_cfg,
            &local_items,
            true,
            &mut include_cycle,
            Some(&mut extra_aliases),
        )?;
        extend_scope_with_type_aliases(&mut s, &local_items, &extra_aliases, inherited_cfg)?;
        Some(s)
    };
    let scope = local_scope.as_ref().unwrap_or(enclosing);

    for stmt in &block.stmts {
        if ctx.violation.is_some() {
            return Ok(());
        }
        match stmt {
            syn::Stmt::Local(local) => {
                let Some(local_cfg) = conjoin_attrs_cfg(inherited_cfg, &local.attrs) else {
                    continue;
                };
                if let Some(init) = &local.init {
                    scan_expr_for_concrete_ports(&init.expr, scope, self_port, &local_cfg, ctx)?;
                    if let Some((_, diverge)) = &init.diverge {
                        scan_expr_for_concrete_ports(diverge, scope, self_port, &local_cfg, ctx)?;
                    }
                }
            }
            syn::Stmt::Item(item) => {
                scan_items_for_concrete_ports(
                    std::slice::from_ref(item),
                    scope,
                    self_port,
                    inherited_cfg,
                    ctx,
                )?;
            }
            syn::Stmt::Expr(expr, _) => {
                scan_expr_for_concrete_ports(expr, scope, self_port, inherited_cfg, ctx)?;
            }
            syn::Stmt::Macro(stmt_mac) => {
                if let Some(mac_cfg) = conjoin_attrs_cfg(inherited_cfg, &stmt_mac.attrs) {
                    scan_macro_for_concrete_ports(&stmt_mac.mac, scope, self_port, &mac_cfg, ctx)?;
                }
            }
        }
    }
    Ok(())
}

struct ConcretePortExprVisitor<'a, 'b> {
    scope: &'a ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    inherited_cfg: CfgExpr,
    ctx: &'a mut ConcretePortScanCtx<'b>,
    err: Option<String>,
}

impl<'ast> syn::visit::Visit<'ast> for ConcretePortExprVisitor<'_, '_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.ctx.violation.is_some() || self.err.is_some() {
            return;
        }
        if let Err(err) = scan_block_for_concrete_ports(
            block,
            self.scope,
            self.self_port,
            &self.inherited_cfg,
            self.ctx,
        ) {
            self.err = Some(err);
        }
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.ctx.violation.is_some() || self.err.is_some() {
            return;
        }
        if let Err(err) = scan_items_for_concrete_ports(
            std::slice::from_ref(item),
            self.scope,
            self.self_port,
            &self.inherited_cfg,
            self.ctx,
        ) {
            self.err = Some(err);
        }
    }

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if self.ctx.violation.is_some() || self.err.is_some() {
            return;
        }
        let Some(next_cfg) = conjoin_attrs_cfg(&self.inherited_cfg, expr_attrs(expr)) else {
            return;
        };
        let prev = std::mem::replace(&mut self.inherited_cfg, next_cfg);
        syn::visit::visit_expr(self, expr);
        self.inherited_cfg = prev;
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if self.ctx.violation.is_some() || self.err.is_some() {
            return;
        }
        let Some(next_cfg) = conjoin_attrs_cfg(&self.inherited_cfg, &arm.attrs) else {
            return;
        };
        let prev = std::mem::replace(&mut self.inherited_cfg, next_cfg);
        syn::visit::visit_arm(self, arm);
        self.inherited_cfg = prev;
    }

    fn visit_field_value(&mut self, field_value: &'ast syn::FieldValue) {
        if self.ctx.violation.is_some() || self.err.is_some() {
            return;
        }
        let Some(next_cfg) = conjoin_attrs_cfg(&self.inherited_cfg, &field_value.attrs) else {
            return;
        };
        let prev = std::mem::replace(&mut self.inherited_cfg, next_cfg);
        syn::visit::visit_field_value(self, field_value);
        self.inherited_cfg = prev;
    }

    fn visit_expr_path(&mut self, expr_path: &'ast syn::ExprPath) {
        if self.ctx.violation.is_some() || self.err.is_some() {
            return;
        }
        if let Some(qself) = &expr_path.qself {
            if let syn::Type::Path(tp) = qself.ty.as_ref()
                && tp.qself.is_none()
            {
                let matched_port = match self.ctx.match_type_path(
                    &tp.path,
                    self.scope,
                    self.self_port,
                    &self.inherited_cfg,
                ) {
                    Ok(port) => port,
                    Err(err) => {
                        self.err = Some(err);
                        return;
                    }
                };
                if let Some(port) = matched_port {
                    let item_name = expr_path.path.segments.last().map(|s| unraw_ident(&s.ident));
                    let is_constructing = if let Some(item_name) = item_name.as_deref() {
                        if qself.position == 0 {
                            self.ctx
                                .info_for_port(port)
                                .is_none_or(|info| info.is_constructing_assoc(item_name))
                        } else {
                            let trait_segs: Vec<String> = expr_path
                                .path
                                .segments
                                .iter()
                                .take(qself.position)
                                .map(|s| unraw_ident(&s.ident))
                                .collect();
                            let resolved_traits = if expr_path.path.leading_colon.is_some() {
                                vec![trait_segs.clone()]
                            } else {
                                match self.scope.resolve_segments(&trait_segs, &self.inherited_cfg)
                                {
                                    Ok(cands) => cands.into_iter().map(|(p, _)| p).collect(),
                                    Err(err) => {
                                        self.err = Some(err);
                                        return;
                                    }
                                }
                            };
                            self.ctx.info_for_port(port).is_none_or(|info| {
                                info.is_constructing_qualified_trait_item(
                                    &trait_segs,
                                    &resolved_traits,
                                    item_name,
                                )
                            })
                        }
                    } else {
                        true
                    };
                    if is_constructing {
                        let line =
                            tp.path.segments.first().map_or(1, |s| s.ident.span().start().line);
                        self.ctx.record_match(port, line);
                        return;
                    }
                }
            }
            syn::visit::visit_expr_path(self, expr_path);
            return;
        }
        match self.ctx.match_expr_path(
            &expr_path.path,
            self.scope,
            self.self_port,
            &self.inherited_cfg,
        ) {
            Ok(Some(port)) => {
                let line =
                    expr_path.path.segments.first().map_or(1, |s| s.ident.span().start().line);
                self.ctx.record_match(port, line);
                return;
            }
            Ok(None) => {}
            Err(err) => {
                self.err = Some(err);
                return;
            }
        }
        syn::visit::visit_expr_path(self, expr_path);
    }

    fn visit_expr_struct(&mut self, expr_struct: &'ast syn::ExprStruct) {
        if self.ctx.violation.is_some() || self.err.is_some() {
            return;
        }
        match self.ctx.match_type_path(
            &expr_struct.path,
            self.scope,
            self.self_port,
            &self.inherited_cfg,
        ) {
            Ok(Some(port)) => {
                let line =
                    expr_struct.path.segments.first().map_or(1, |s| s.ident.span().start().line);
                self.ctx.record_match(port, line);
                if self.ctx.violation.is_some() {
                    return;
                }
            }
            Ok(None) => {}
            Err(err) => {
                self.err = Some(err);
                return;
            }
        }
        syn::visit::visit_expr_struct(self, expr_struct);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.ctx.violation.is_some() || self.err.is_some() {
            return;
        }
        if let Err(err) = scan_macro_for_concrete_ports(
            mac,
            self.scope,
            self.self_port,
            &self.inherited_cfg,
            self.ctx,
        ) {
            self.err = Some(err);
        }
    }
}

fn expr_attrs(expr: &syn::Expr) -> &[syn::Attribute] {
    match expr {
        syn::Expr::Array(e) => &e.attrs,
        syn::Expr::Assign(e) => &e.attrs,
        syn::Expr::Async(e) => &e.attrs,
        syn::Expr::Await(e) => &e.attrs,
        syn::Expr::Binary(e) => &e.attrs,
        syn::Expr::Block(e) => &e.attrs,
        syn::Expr::Break(e) => &e.attrs,
        syn::Expr::Call(e) => &e.attrs,
        syn::Expr::Cast(e) => &e.attrs,
        syn::Expr::Closure(e) => &e.attrs,
        syn::Expr::Const(e) => &e.attrs,
        syn::Expr::Continue(e) => &e.attrs,
        syn::Expr::Field(e) => &e.attrs,
        syn::Expr::ForLoop(e) => &e.attrs,
        syn::Expr::Group(e) => &e.attrs,
        syn::Expr::If(e) => &e.attrs,
        syn::Expr::Index(e) => &e.attrs,
        syn::Expr::Let(e) => &e.attrs,
        syn::Expr::Lit(e) => &e.attrs,
        syn::Expr::Loop(e) => &e.attrs,
        syn::Expr::Macro(e) => &e.attrs,
        syn::Expr::Match(e) => &e.attrs,
        syn::Expr::MethodCall(e) => &e.attrs,
        syn::Expr::Paren(e) => &e.attrs,
        syn::Expr::Path(e) => &e.attrs,
        syn::Expr::Range(e) => &e.attrs,
        syn::Expr::Reference(e) => &e.attrs,
        syn::Expr::Repeat(e) => &e.attrs,
        syn::Expr::Return(e) => &e.attrs,
        syn::Expr::Struct(e) => &e.attrs,
        syn::Expr::Try(e) => &e.attrs,
        syn::Expr::TryBlock(e) => &e.attrs,
        syn::Expr::Tuple(e) => &e.attrs,
        syn::Expr::Unary(e) => &e.attrs,
        syn::Expr::Unsafe(e) => &e.attrs,
        syn::Expr::While(e) => &e.attrs,
        syn::Expr::Yield(e) => &e.attrs,
        _ => &[],
    }
}

fn scan_expr_for_concrete_ports(
    expr: &syn::Expr,
    scope: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    inherited_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    let mut visitor = ConcretePortExprVisitor {
        scope,
        self_port,
        inherited_cfg: inherited_cfg.clone(),
        ctx,
        err: None,
    };
    syn::visit::Visit::visit_expr(&mut visitor, expr);
    if let Some(err) = visitor.err {
        return Err(err);
    }
    Ok(())
}

fn scan_macro_tokens_for_concrete_ports(
    tokens: TokenStream,
    scope: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    inherited_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    if ctx.violation.is_some() {
        return Ok(());
    }
    let expr_list_parser =
        syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated;
    if let Ok(exprs) = syn::parse::Parser::parse2(expr_list_parser, tokens.clone()) {
        for expr in &exprs {
            scan_expr_for_concrete_ports(expr, scope, self_port, inherited_cfg, ctx)?;
        }
        return Ok(());
    }
    let repeat_parser =
        |input: syn::parse::ParseStream<'_>| -> syn::Result<(syn::Expr, syn::Expr)> {
            let elem: syn::Expr = input.parse()?;
            let _semi: syn::Token![;] = input.parse()?;
            let count: syn::Expr = input.parse()?;
            if !input.is_empty() {
                return Err(input.error("unexpected trailing tokens in repeat macro"));
            }
            Ok((elem, count))
        };
    if let Ok((elem, count)) = syn::parse::Parser::parse2(repeat_parser, tokens.clone()) {
        scan_expr_for_concrete_ports(&elem, scope, self_port, inherited_cfg, ctx)?;
        scan_expr_for_concrete_ports(&count, scope, self_port, inherited_cfg, ctx)?;
        return Ok(());
    }
    if let Ok(stmts) = syn::parse::Parser::parse2(syn::Block::parse_within, tokens.clone()) {
        let block = syn::Block { brace_token: syn::token::Brace::default(), stmts };
        return scan_block_for_concrete_ports(&block, scope, self_port, inherited_cfg, ctx);
    }
    if let Ok(file) = syn::parse2::<syn::File>(tokens.clone()) {
        let mut child = ImportScope::from_items(
            ctx.crate_ident,
            Some(scope),
            true,
            inherited_cfg,
            &file.items,
        )?;
        extend_scope_with_type_aliases(&mut child, &file.items, &[], inherited_cfg)?;
        return scan_items_for_concrete_ports(&file.items, &child, self_port, inherited_cfg, ctx);
    }

    // Fallback for mixed DSL macros (e.g. `matches!(expr, pat)`): split top-level
    // clauses on `,` / `;` / `=>` and recurse into nested token groups.
    let stream_tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut chunk = Vec::new();
    let mut i = 0;
    while i < stream_tokens.len() {
        let is_fat_arrow = matches!(
            (&stream_tokens[i], stream_tokens.get(i + 1)),
            (TokenTree::Punct(p1), Some(TokenTree::Punct(p2)))
                if p1.as_char() == '=' && p2.as_char() == '>'
        );
        let is_sep =
            matches!(&stream_tokens[i], TokenTree::Punct(p) if matches!(p.as_char(), ',' | ';'));
        if is_fat_arrow || is_sep {
            if !chunk.is_empty() {
                scan_macro_fallback_chunk(
                    std::mem::take(&mut chunk),
                    scope,
                    self_port,
                    inherited_cfg,
                    ctx,
                )?;
            }
            i += if is_fat_arrow { 2 } else { 1 };
            continue;
        }
        chunk.push(stream_tokens[i].clone());
        i += 1;
    }
    if !chunk.is_empty() {
        scan_macro_fallback_chunk(chunk, scope, self_port, inherited_cfg, ctx)?;
    }
    Ok(())
}

fn scan_macro_fallback_chunk(
    chunk: Vec<TokenTree>,
    scope: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    inherited_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    if ctx.violation.is_some() {
        return Ok(());
    }
    let chunk_stream: TokenStream = chunk.iter().cloned().collect();
    if let Ok(expr) = syn::parse2::<syn::Expr>(chunk_stream) {
        return scan_expr_for_concrete_ports(&expr, scope, self_port, inherited_cfg, ctx);
    }
    for tt in chunk {
        if let TokenTree::Group(group) = tt {
            scan_macro_tokens_for_concrete_ports(
                group.stream(),
                scope,
                self_port,
                inherited_cfg,
                ctx,
            )?;
        }
    }
    Ok(())
}

fn scan_macro_for_concrete_ports(
    mac: &syn::Macro,
    scope: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    inherited_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    if is_inert_macro_path(&mac.path) || is_macro_rules_path(&mac.path) {
        return Ok(());
    }
    if let Some(inc_file) =
        resolve_include_macro_file_strict(mac, ctx.file_dir, ctx.pkg_dir, ctx.source_file)?
    {
        let canonical = fs::canonicalize(&inc_file).unwrap_or_else(|_| inc_file.clone());
        if !ctx.active_stack.insert(canonical.clone()) {
            return Ok(());
        }
        let inc_result = (|| {
            let content = fs::read_to_string(&inc_file)
                .map_err(|err| format!("failed to read `{}`: {err}", inc_file.display()))?;
            let parsed = syn::parse_file(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", inc_file.display()))?;
            let Some(inc_cfg) = conjoin_attrs_cfg(inherited_cfg, &parsed.attrs) else {
                return Ok(());
            };
            let inc_rel = normalize_repo_rel_path(ctx.repo_root, &inc_file);
            let inc_dir = inc_file.parent().unwrap_or_else(|| Path::new(""));
            let mut inc_ctx = ConcretePortScanCtx {
                repo_root: ctx.repo_root,
                pkg_dir: ctx.pkg_dir,
                source_file: &inc_file,
                file_dir: inc_dir,
                path_attr_dir: inc_dir,
                submod_dir: inc_dir,
                crate_ident: ctx.crate_ident,
                rel_file: &inc_rel,
                catalog: ctx.catalog,
                allowed_pairs: ctx.allowed_pairs,
                active_stack: ctx.active_stack,
                observed_allowances: ctx.observed_allowances,
                violation: None,
            };
            scan_items_for_concrete_ports(&parsed.items, scope, self_port, &inc_cfg, &mut inc_ctx)?;
            if let Some(err) = inc_ctx.violation {
                ctx.violation = Some(err);
            }
            Ok(())
        })();
        ctx.active_stack.remove(&canonical);
        return inc_result;
    }
    scan_macro_tokens_for_concrete_ports(mac.tokens.clone(), scope, self_port, inherited_cfg, ctx)
}

/// Enforce that every documented `cargo xtask <cmd>` in `AGENTS.md`, `docs/`,
/// `spec/`, and `skills/` parses as a real `TaskCommand` unless explicitly
/// annotated `planned (<TASK-ID>)` on the same sentence/line.
pub(crate) fn check_xtask_command_doc_parity(repo_root: &Path) -> Result<(), String> {
    let mut md_files = Vec::new();
    let agents_md = repo_root.join("AGENTS.md");
    if agents_md.is_file() {
        md_files.push(agents_md);
    }
    for root in ["docs", "spec", "skills"] {
        let mut dir_files = Vec::new();
        collect_files(&repo_root.join(root), &mut dir_files)?;
        dir_files.sort();
        for file in dir_files {
            if file.extension().and_then(|e| e.to_str()) == Some("md") {
                md_files.push(file);
            }
        }
    }

    for file in md_files {
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        check_xtask_commands_in_markdown(&file, &content)?;
    }

    Ok(())
}

fn check_xtask_commands_in_markdown(file: &Path, content: &str) -> Result<(), String> {
    let lines: Vec<&str> = content.lines().collect();
    let mut active_fence: Option<(u8, usize)> = None;

    for (line_idx, &line) in lines.iter().enumerate() {
        if let Some((fence_byte, fence_len)) = active_fence {
            if is_closing_fence(line, fence_byte, fence_len) {
                active_fence = None;
                continue;
            }
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            for cmd in extract_cargo_xtask_subcommands(trimmed) {
                if !crate::is_valid_xtask_command(cmd) && !contains_nonempty_planned_paren(line) {
                    return Err(format!(
                        "unknown `cargo xtask {cmd}` in fenced code block at `{}:{}` (not a valid TaskCommand)",
                        file.display(),
                        line_idx + 1,
                    ));
                }
            }
            continue;
        }

        if let Some(fence) = parse_opening_fence(line) {
            active_fence = Some(fence);
            continue;
        }

        for (span_start, span_end, span_text) in extract_inline_backtick_spans(line) {
            for cmd in extract_cargo_xtask_subcommands(span_text) {
                if crate::is_valid_xtask_command(cmd) {
                    continue;
                }
                if has_planned_annotation_in_sentence(&lines, line_idx, span_start, span_end) {
                    continue;
                }
                return Err(format!(
                    "unknown `cargo xtask {cmd}` documented at `{}:{}` (not a valid TaskCommand and not annotated `planned (<TASK-ID>)` on the same sentence/line)",
                    file.display(),
                    line_idx + 1,
                ));
            }
        }
    }

    Ok(())
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start();
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    (count >= 3).then_some((first, count))
}

fn is_closing_fence(line: &str, fence_byte: u8, min_len: usize) -> bool {
    let trimmed = line.trim();
    let count = trimmed.bytes().take_while(|&b| b == fence_byte).count();
    count >= min_len && count == trimmed.len()
}

fn extract_inline_backtick_spans(line: &str) -> Vec<(usize, usize, &str)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0;

    while i < len {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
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
            spans.push((tick_start, close_end, &line[content_start..close_start]));
            i = close_end;
        }
    }

    spans
}

fn extract_cargo_xtask_subcommands(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut cmds = Vec::new();
    let mut idx = 0;

    while idx < len {
        let Some(rel) = text[idx..].find("cargo") else {
            break;
        };
        let cargo_start = idx + rel;
        let cargo_end = cargo_start + "cargo".len();
        let prev_ok = cargo_start == 0
            || bytes[cargo_start - 1].is_ascii_whitespace()
            || matches!(bytes[cargo_start - 1], b';' | b'&' | b'|' | b'(' | b',');
        idx = cargo_end;
        if !prev_ok || cargo_end >= len || !bytes[cargo_end].is_ascii_whitespace() {
            continue;
        }

        let mut cur = cargo_end;
        while cur < len && matches!(bytes[cur], b' ' | b'\t') {
            cur += 1;
        }
        if !text[cur..].starts_with("xtask") {
            continue;
        }
        let xtask_end = cur + "xtask".len();
        if xtask_end < len && !bytes[xtask_end].is_ascii_whitespace() {
            continue;
        }

        let mut sub_start = xtask_end;
        while sub_start < len && matches!(bytes[sub_start], b' ' | b'\t') {
            sub_start += 1;
        }
        if sub_start >= len {
            continue;
        }
        let mut sub_end = sub_start;
        while sub_end < len && !bytes[sub_end].is_ascii_whitespace() {
            sub_end += 1;
        }
        let raw_token = text[sub_start..sub_end].trim_end_matches([';', ',', ')', ']', '.']);
        if raw_token.is_empty()
            || raw_token.starts_with('-')
            || (raw_token.starts_with('<') && raw_token.ends_with('>'))
        {
            continue;
        }
        cmds.push(raw_token);
        idx = sub_end;
    }

    cmds
}

fn is_clause_boundary_after(bytes: &[u8], pos: usize) -> bool {
    match bytes[pos] {
        b'|' => true,
        b'.' | b';' | b'!' | b'?' => pos + 1 == bytes.len() || bytes[pos + 1].is_ascii_whitespace(),
        _ => false,
    }
}

fn is_markdown_block_break(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with('|')
        || parse_opening_fence(line).is_some()
}

fn starts_markdown_list_item(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && trimmed.as_bytes().get(digits) == Some(&b'.')
        && trimmed.as_bytes().get(digits + 1) == Some(&b' ')
}

fn has_planned_annotation_in_sentence(
    lines: &[&str],
    line_idx: usize,
    span_start: usize,
    span_end: usize,
) -> bool {
    let line = lines[line_idx];
    let bytes = line.as_bytes();

    let mut prefix_start = 0usize;
    let mut p = span_start;
    while p > 0 {
        p -= 1;
        if is_clause_boundary_after(bytes, p) {
            prefix_start = p + 1;
            break;
        }
    }

    let mut suffix_end = bytes.len();
    for (q, _) in bytes.iter().enumerate().skip(span_end) {
        if is_clause_boundary_after(bytes, q) {
            suffix_end = q + 1;
            break;
        }
    }

    let mut parts: Vec<&str> = Vec::new();

    if prefix_start == 0 && !line.trim_start().starts_with('|') && !starts_markdown_list_item(line)
    {
        let mut back_parts: Vec<&str> = Vec::new();
        let mut cur = line_idx;
        while cur > 0 {
            cur -= 1;
            let prev = lines[cur];
            if is_markdown_block_break(prev) {
                break;
            }
            let prev_trimmed = prev.trim_end();
            if prev_trimmed.ends_with(['.', ';', '!', '?']) {
                break;
            }
            let prev_bytes = prev.as_bytes();
            let mut cut = 0usize;
            for q in (0..prev_bytes.len()).rev() {
                if is_clause_boundary_after(prev_bytes, q) {
                    cut = q + 1;
                    break;
                }
            }
            back_parts.push(&prev[cut..]);
            if cut > 0 || starts_markdown_list_item(prev) {
                break;
            }
        }
        back_parts.reverse();
        parts.extend(back_parts);
    }

    parts.push(&line[prefix_start..suffix_end]);

    if suffix_end == bytes.len()
        && !line.trim_start().starts_with('|')
        && !line.trim_end().ends_with(['.', ';', '!', '?'])
    {
        let mut cur = line_idx + 1;
        while cur < lines.len() {
            let next = lines[cur];
            if is_markdown_block_break(next) || starts_markdown_list_item(next) {
                break;
            }
            let next_bytes = next.as_bytes();
            let mut cut = next_bytes.len();
            for q in 0..next_bytes.len() {
                if is_clause_boundary_after(next_bytes, q) {
                    cut = q + 1;
                    break;
                }
            }
            parts.push(&next[..cut]);
            if cut < next_bytes.len() || next.trim_end().ends_with(['.', ';', '!', '?']) {
                break;
            }
            cur += 1;
        }
    }

    let sentence = parts.join(" ");
    contains_nonempty_planned_paren(&sentence)
}

fn contains_nonempty_planned_paren(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("planned (") {
        let after_open = &rest[pos + "planned (".len()..];
        if let Some(close) = after_open.find(')') {
            let inside = after_open[..close].trim().trim_matches('`').trim();
            if !inside.is_empty() {
                return true;
            }
        }
        rest = after_open;
    }
    false
}

/// Shrinking allow-list of completed `plan.yaml` tasks with pre-existing
/// zero-padded unresolvable `git_head_revision` OIDs.
///
/// Origin task: `T-VERIFY-GATE-AND-DOC-HONESTY`.
/// Revisit when: `T-AUDIT-COMPLETED-PLAN-CLAUSE-PARITY` (or coordinator repair
/// on `main`) restores both authoritative commit OIDs; stale entries fail
/// `cargo xtask verify` until removed.
const PLAN_BROKEN_OID_ALLOWLIST: &[&str] = &["T-BUG-PLAN-RUNNER-SCOPE-LOOKUP", "T-STORE-DURABLE"];

/// Shrinking allow-list of pre-v3 completed `plan.yaml` tasks that predate the
/// `evidence:` / `evidence_waived:` requirement.
///
/// Origin task: `T-VERIFY-GATE-AND-DOC-HONESTY`.
/// Revisit when: `T-AUDIT-COMPLETED-PLAN-CLAUSE-PARITY` backfills `evidence:`
/// or `evidence_waived:` records; stale entries fail `cargo xtask verify` until
/// removed. No new completed task may omit evidence.
const PLAN_MISSING_EVIDENCE_ALLOWLIST: &[&str] = &[
    "T-ADAPTER-CLI-EXEC-MODE",
    "T-BACKFILL-GHERKIN-PARITY",
    "T-BUG-ADAPTER-ASYNC-HARDEN",
    "T-BUG-ADAPTER-BOUNDS-AND-CLOCK",
    "T-BUG-ADAPTER-CLOCK-CODEX",
    "T-BUG-ADAPTER-KILL-CODEX",
    "T-BUG-ADAPTER-PASS41",
    "T-BUG-ADAPTER-PASS48",
    "T-BUG-ADAPTER-PASS58",
    "T-BUG-ADAPTER-TERM-AND-DEADLINE",
    "T-BUG-ATLAS-VERUS-SCHEMARS",
    "T-BUG-BUDGET-STATUS-AND-FLOOD",
    "T-BUG-CHILD-ENV-PASSTHROUGH",
    "T-BUG-COMPOSITE-ENTRY-AUTH",
    "T-BUG-CONTEXT-AND-PLAN-BOUNDS",
    "T-BUG-CONTEXT-MONOTONE-CODEX",
    "T-BUG-CONTEXT-PLAN-PASS38",
    "T-BUG-CONTEXT-PLAN-PASS52",
    "T-BUG-COORD-RECOVERY-HARDENING",
    "T-BUG-COORD-RECOVERY-PASS36",
    "T-BUG-COORD-RECOVERY-PASS46",
    "T-BUG-DST-COV-ARGS",
    "T-BUG-DST-COV-PASS50",
    "T-BUG-DST-COV-PASS55",
    "T-BUG-DST-COV-PASS59",
    "T-BUG-FLOCK-FORK-UNLOCK",
    "T-BUG-KERNEL-CANCEL-RETRY-AND-SPLICE",
    "T-BUG-LINUX-CLIPPY-RUNNER",
    "T-BUG-MADO-CI-CONFIG",
    "T-BUG-PLAN-PARSER-CODEX",
    "T-BUG-PLAN-PARSER-W2",
    "T-BUG-PLAN-RUNNER-SCOPE-LOOKUP",
    "T-BUG-PROCESS-GROUP-AND-ENV",
    "T-BUG-RECONCILE-PASS39",
    "T-BUG-RECONCILE-PASS43",
    "T-BUG-RECONCILE-PASS47",
    "T-BUG-RECONCILE-PASS54",
    "T-BUG-RECOVERY-CANCEL-CODEX",
    "T-BUG-RECOVERY-RECONCILE-AND-TRUNCATION",
    "T-BUG-RECOVERY-RECONCILE-CODEX",
    "T-BUG-REPORT-ACK-RECOVERY",
    "T-BUG-SETSID-BOUNDARY",
    "T-BUG-SPLICE-PASS40",
    "T-BUG-SPLICE-WORKFLOW-VALIDITY",
    "T-BUG-STATUS-DISPOSITION-ORDER",
    "T-BUG-STORE-DURABLE-CODEX",
    "T-BUG-VERIFY-PORT-PARITY-PASS51",
    "T-BUG-VERIFY-PORT-PARITY-PASS56",
    "T-BUG-VERIFY-PORT-PARITY-PASS63",
    "T-BUG-VERIN-PROPTEST-UNIFY",
    "T-DEPS-VERIN-PORTABLE-PIN",
    "T-EFF-ATLAS-CODEX",
    "T-EFF-ATLAS-DETERMINISTIC-WORKFLOWS",
    "T-EFF-ATLAS-PASS42",
    "T-EFF-CONTEXT-JOIN-SCALE",
    "T-MODEL-STATE-SPACE-CODEX",
    "T-RUN-PLAN-CLI",
    "T-SEAM-CLOCK-AND-PROCESS-CONTROL",
    "T-STORE-DURABLE",
    "T-TEST-ATLAS-RTI-HARDENING",
    "T-TEST-ATLAS-RTI-PASS57",
    "T-TEST-SPLICE-ORACLE-PASS53",
    "T-TEST-SPLICE-RTI-HARDENING",
    "T-VERIFY-GATE-HARDENING-CODEX",
    "T-VERIFY-GATE-HARDENING-R3",
    "T-VERIFY-PORT-PARITY",
    "T-VERIFY-SYN-CODEX",
    "T-VERIFY-VERIN-PIN-CODEX",
    "T-XTASK-NEXTEST",
];

struct CompletedPlanTask {
    id: String,
    git_head_revision: Option<String>,
    has_evidence_or_waiver: bool,
    is_decision_record: bool,
}

/// Enforce that every `completed` task in `plan.yaml` has a resolvable
/// `git_head_revision` commit OID and a non-empty `evidence:` or
/// `evidence_waived:` field, governed by shrinking allow-lists for pre-v3 debt.
pub(crate) fn check_plan_yaml_provenance(repo_root: &Path) -> Result<(), String> {
    check_plan_yaml_provenance_with(
        repo_root,
        PLAN_BROKEN_OID_ALLOWLIST,
        PLAN_MISSING_EVIDENCE_ALLOWLIST,
    )
}

fn check_plan_yaml_provenance_with(
    repo_root: &Path,
    broken_oid_allowlist: &[&str],
    missing_evidence_allowlist: &[&str],
) -> Result<(), String> {
    let plan_path = repo_root.join("plan.yaml");
    if !plan_path.is_file() {
        return Err(format!("missing plan manifest `{}`", plan_path.display()));
    }
    let content = fs::read_to_string(&plan_path)
        .map_err(|err| format!("failed to read `{}`: {err}", plan_path.display()))?;
    let completed = parse_completed_plan_tasks(&plan_path, &content)?;

    let missing_ev_allowed: BTreeSet<&str> = missing_evidence_allowlist.iter().copied().collect();
    let mut observed_missing_ev = BTreeSet::new();
    for task in &completed {
        if !task.has_evidence_or_waiver {
            if missing_ev_allowed.contains(task.id.as_str()) {
                observed_missing_ev.insert(task.id.clone());
            } else {
                return Err(format!(
                    "completed task `{}` in `{}` lacks non-empty `evidence:` or `evidence_waived:`",
                    task.id,
                    plan_path.display(),
                ));
            }
        }
    }
    for &allowed in missing_evidence_allowlist {
        if !observed_missing_ev.contains(allowed) {
            return Err(format!(
                "stale PLAN_MISSING_EVIDENCE_ALLOWLIST entry `{allowed}`: remove it from `xtask/src/verify_checks.rs` to tighten the ratchet"
            ));
        }
    }

    let syntax_valid_oids: Vec<&str> = completed
        .iter()
        .filter_map(|task| task.git_head_revision.as_deref())
        .filter(|rev| is_valid_git_oid_syntax(rev))
        .collect();
    let is_shallow = is_git_shallow_repository(repo_root)?;
    let resolved_commits: BTreeSet<String> = if is_shallow {
        BTreeSet::new()
    } else {
        resolve_git_commit_oids_batch(repo_root, &syntax_valid_oids)?
    };

    let broken_oid_allowed: BTreeSet<&str> = broken_oid_allowlist.iter().copied().collect();
    let mut observed_broken_oids = BTreeSet::new();
    for task in &completed {
        let oid_problem = match task.git_head_revision.as_deref() {
            None if task.is_decision_record => None,
            None => Some("missing `git_head_revision`".to_owned()),
            Some(rev) if !is_valid_git_oid_syntax(rev) => {
                Some(format!("invalid OID syntax `{rev}`"))
            }
            Some(rev) if is_shallow => is_zero_padded_placeholder_oid(rev)
                .then(|| format!("zero-padded placeholder OID `{rev}`")),
            Some(rev) => (!resolved_commits.contains(rev))
                .then(|| format!("unresolvable commit OID `{rev}`")),
        };
        if let Some(reason) = oid_problem {
            if broken_oid_allowed.contains(task.id.as_str()) {
                observed_broken_oids.insert(task.id.clone());
            } else {
                return Err(format!(
                    "completed task `{}` in `{}` has invalid `git_head_revision`: {reason}",
                    task.id,
                    plan_path.display(),
                ));
            }
        }
    }
    for &allowed in broken_oid_allowlist {
        if !observed_broken_oids.contains(allowed) {
            return Err(format!(
                "stale PLAN_BROKEN_OID_ALLOWLIST entry `{allowed}`: remove it from `xtask/src/verify_checks.rs` to tighten the ratchet"
            ));
        }
    }

    Ok(())
}

fn yaml_value_is_non_empty(val: &Yaml) -> bool {
    match val {
        Yaml::String(s) => !s.trim().is_empty(),
        Yaml::Array(arr) => !arr.is_empty(),
        Yaml::Hash(map) => !map.is_empty(),
        Yaml::Integer(_) | Yaml::Real(_) | Yaml::Boolean(_) => true,
        Yaml::Null | Yaml::Alias(_) | Yaml::BadValue => false,
    }
}

fn parse_completed_plan_tasks(
    plan_path: &Path,
    content: &str,
) -> Result<Vec<CompletedPlanTask>, String> {
    let docs = YamlLoader::load_from_str(content)
        .map_err(|err| format!("failed to parse YAML in `{}`: {err}", plan_path.display()))?;
    let Some(root) = docs.first().and_then(Yaml::as_hash) else {
        return Err(format!("expected top-level YAML mapping in `{}`", plan_path.display()));
    };
    let tasks_key = Yaml::String("tasks".to_owned());
    let Some(tasks) = root.get(&tasks_key).and_then(Yaml::as_vec) else {
        return Err(format!("missing `tasks:` sequence in `{}`", plan_path.display()));
    };

    let id_key = Yaml::String("id".to_owned());
    let status_key = Yaml::String("status".to_owned());
    let rev_key = Yaml::String("git_head_revision".to_owned());
    let ev_key = Yaml::String("evidence".to_owned());
    let waived_key = Yaml::String("evidence_waived".to_owned());
    let decision_key = Yaml::String("decision".to_owned());
    let answer_key = Yaml::String("answer".to_owned());
    let decision_maker_key = Yaml::String("decision_maker".to_owned());

    let mut seen_ids = BTreeSet::new();
    let mut completed = Vec::new();
    for (idx, item) in tasks.iter().enumerate() {
        let Some(map) = item.as_hash() else {
            return Err(format!(
                "task entry #{idx} in `{}` is not a YAML mapping",
                plan_path.display(),
            ));
        };
        let Some(id) = map.get(&id_key).and_then(Yaml::as_str).map(str::trim) else {
            return Err(format!(
                "task entry #{idx} in `{}` is missing string `id`",
                plan_path.display(),
            ));
        };
        if id.is_empty() {
            return Err(format!("task entry #{idx} in `{}` has empty `id`", plan_path.display()));
        }
        if !seen_ids.insert(id.to_owned()) {
            return Err(format!("duplicate task `id` `{id}` in `{}`", plan_path.display()));
        }
        let status = map.get(&status_key).and_then(Yaml::as_str).map_or("", str::trim);
        if status != "completed" {
            continue;
        }
        let git_head_revision = map
            .get(&rev_key)
            .and_then(Yaml::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let has_evidence = map.get(&ev_key).is_some_and(yaml_value_is_non_empty);
        let has_waiver = map.get(&waived_key).is_some_and(yaml_value_is_non_empty);
        let is_decision_record = map.get(&decision_key).and_then(Yaml::as_hash).is_some_and(|d| {
            d.get(&answer_key).is_some_and(yaml_value_is_non_empty)
                && d.get(&decision_maker_key).is_some_and(yaml_value_is_non_empty)
                && d.get(&ev_key).is_some_and(yaml_value_is_non_empty)
        });
        completed.push(CompletedPlanTask {
            id: id.to_owned(),
            git_head_revision,
            has_evidence_or_waiver: has_evidence || has_waiver || is_decision_record,
            is_decision_record,
        });
    }

    Ok(completed)
}

fn is_valid_git_oid_syntax(rev: &str) -> bool {
    (7..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_zero_padded_placeholder_oid(rev: &str) -> bool {
    rev.len() == 40 && rev.ends_with("0000000000000000")
}

fn is_git_shallow_repository(repo_root: &Path) -> Result<bool, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--is-shallow-repository"])
        .output()
        .map_err(|err| format!("failed to run `git rev-parse --is-shallow-repository`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`git rev-parse --is-shallow-repository` failed in `{}`: {}",
            repo_root.display(),
            stderr.trim(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "true")
}

fn resolve_git_commit_oids_batch(
    repo_root: &Path,
    oids: &[&str],
) -> Result<BTreeSet<String>, String> {
    let mut unique: Vec<&str> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for &oid in oids {
        if seen.insert(oid) {
            unique.push(oid);
        }
    }
    if unique.is_empty() {
        return Ok(BTreeSet::new());
    }

    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--batch-check=%(objecttype)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn `git cat-file --batch-check`: {err}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        for oid in &unique {
            writeln!(stdin, "{oid}")
                .map_err(|err| format!("failed to write OID to `git cat-file`: {err}"))?;
        }
    }

    let output =
        child.wait_with_output().map_err(|err| format!("failed to await `git cat-file`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git cat-file --batch-check` failed: {}", stderr.trim()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() != unique.len() {
        return Err(format!(
            "`git cat-file --batch-check` returned {} lines for {} OIDs",
            lines.len(),
            unique.len(),
        ));
    }

    let mut resolved = BTreeSet::new();
    for (oid, line) in unique.iter().zip(lines.iter()) {
        if line.trim() == "commit" {
            resolved.insert((*oid).to_owned());
        }
    }
    Ok(resolved)
}

/// Verify that `docs/architecture.md` stays synchronized with root `Cargo.toml`
/// workspace members and `PUBLIC_TRAIT_MANIFEST` (every workspace package is
/// documented, zero stale `symbiote-*` crate names appear, and the trait
/// inventory table matches `PUBLIC_TRAIT_MANIFEST` in both directions).
pub(crate) fn check_architecture_doc_parity(repo_root: &Path) -> Result<(), String> {
    check_architecture_doc_parity_with(repo_root, PUBLIC_TRAIT_MANIFEST)
}

fn check_architecture_doc_parity_with(
    repo_root: &Path,
    manifest: &[PublicTraitManifestEntry],
) -> Result<(), String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let root_toml = fs::read_to_string(&root_manifest)
        .map_err(|err| format!("failed to read `{}`: {err}", root_manifest.display()))?;
    let root_table: toml::Table = toml::from_str(&root_toml)
        .map_err(|err| format!("failed to parse `{}`: {err}", root_manifest.display()))?;
    let manifest_paths = discover_workspace_member_manifests(repo_root, &root_table)?;

    let mut workspace_packages: BTreeSet<String> = BTreeSet::new();
    for manifest_path in manifest_paths {
        let content = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let parsed: toml::Table = toml::from_str(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        let pkg_name = parsed
            .get("package")
            .and_then(toml::Value::as_table)
            .and_then(|pkg| pkg.get("name"))
            .and_then(toml::Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("missing `[package] name` in `{}`", manifest_path.display()))?;
        workspace_packages.insert(pkg_name.to_owned());
    }

    let arch_path = repo_root.join("docs/architecture.md");
    let arch_md = fs::read_to_string(&arch_path)
        .map_err(|err| format!("failed to read `{}`: {err}", arch_path.display()))?;

    let mut backtick_tokens: BTreeSet<String> = BTreeSet::new();
    for line in arch_md.lines() {
        for tok in extract_backtick_tokens(line) {
            backtick_tokens.insert(tok.to_owned());
        }
    }

    for pkg in &workspace_packages {
        if !backtick_tokens.contains(pkg) {
            return Err(format!(
                "workspace package `{pkg}` is missing from `{}`",
                arch_path.display(),
            ));
        }
    }

    for tok in &backtick_tokens {
        let is_crate_token = tok.starts_with("symbiote-")
            && tok.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if is_crate_token && !workspace_packages.contains(tok) {
            return Err(format!(
                "stale crate reference `{tok}` in `{}` does not match any workspace package",
                arch_path.display(),
            ));
        }
    }

    let doc_traits = parse_architecture_trait_inventory(&arch_md)
        .map_err(|err| format!("invalid trait inventory in `{}`: {err}", arch_path.display()))?;

    let mut manifest_map: BTreeMap<(&str, &str), PublicTraitKind> = BTreeMap::new();
    for entry in manifest {
        if manifest_map.insert((entry.crate_name, entry.trait_name), entry.kind).is_some() {
            return Err(format!(
                "duplicate `PUBLIC_TRAIT_MANIFEST` entry `{}::{}`",
                entry.crate_name, entry.trait_name
            ));
        }
    }

    for ((crate_name, trait_name), expected_kind) in &manifest_map {
        let key = ((*crate_name).to_owned(), (*trait_name).to_owned());
        match doc_traits.get(&key) {
            None => {
                return Err(format!(
                    "`PUBLIC_TRAIT_MANIFEST` entry `{crate_name}::{trait_name}` ({expected_kind:?}) is missing from `{}` inventory table",
                    arch_path.display(),
                ));
            }
            Some(actual_kind) if actual_kind != expected_kind => {
                return Err(format!(
                    "`{}` lists `{crate_name}::{trait_name}` as `{actual_kind:?}`, expected `{expected_kind:?}`",
                    arch_path.display(),
                ));
            }
            Some(_) => {}
        }
    }

    for (crate_name, trait_name) in doc_traits.keys() {
        if !manifest_map.contains_key(&(crate_name.as_str(), trait_name.as_str())) {
            return Err(format!(
                "stale trait inventory entry `{crate_name}::{trait_name}` in `{}` is not in `PUBLIC_TRAIT_MANIFEST`",
                arch_path.display(),
            ));
        }
    }

    Ok(())
}

fn parse_architecture_trait_inventory(
    arch_md: &str,
) -> Result<BTreeMap<(String, String), PublicTraitKind>, String> {
    let mut in_table = false;
    let mut found_table = false;
    let mut entries: BTreeMap<(String, String), PublicTraitKind> = BTreeMap::new();

    for (line_idx, line) in arch_md.lines().enumerate() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            if in_table {
                in_table = false;
            }
            continue;
        }
        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if !in_table {
            if cells.len() >= 3
                && cells[0].eq_ignore_ascii_case("Crate")
                && cells[1].eq_ignore_ascii_case("Trait")
                && cells[2].eq_ignore_ascii_case("Kind")
            {
                in_table = true;
                found_table = true;
            }
            continue;
        }
        if cells.first().is_some_and(|c| {
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch.is_ascii_whitespace())
        }) {
            continue;
        }
        if cells.len() < 3 {
            return Err(format!(
                "trait inventory row on line {} has {} columns (expected at least 3)",
                line_idx + 1,
                cells.len(),
            ));
        }
        let crate_name = cells[0].trim_matches('`').trim();
        let trait_name = cells[1].trim_matches('`').trim();
        let kind_raw = cells[2].trim_matches('`').trim();
        if crate_name.is_empty() || trait_name.is_empty() {
            return Err(format!(
                "trait inventory row on line {} has empty Crate or Trait cell",
                line_idx + 1,
            ));
        }
        let kind = match kind_raw {
            "Port" => PublicTraitKind::Port,
            "DomainTrait" => PublicTraitKind::DomainTrait,
            other => {
                return Err(format!(
                    "line {} (`{crate_name}::{trait_name}`): invalid Kind `{other}` (expected `Port` or `DomainTrait`)",
                    line_idx + 1,
                ));
            }
        };
        if entries.insert((crate_name.to_owned(), trait_name.to_owned()), kind).is_some() {
            return Err(format!(
                "duplicate trait inventory entry `{crate_name}::{trait_name}` on line {}",
                line_idx + 1,
            ));
        }
    }

    if !found_table {
        return Err(
            "missing trait inventory table header `| Crate | Trait | Kind | ... |`".to_owned()
        );
    }

    Ok(entries)
}

/// Maximum valid architectural tier value declared in `[package.metadata.symbiote] tier`.
const MAX_SYMBIOTE_CRATE_TIER: u8 = 5;

/// Intentional intra-tier dependency edges that belong to the target architecture.
const ALLOWED_INTRA_TIER_DESIGN_EDGES: &[(&str, &str)] =
    &[("symbiote-scheduler", "symbiote-kernel")];

/// Shrinking debt allowlist of lateral same-tier workspace dependencies.
///
/// Motivating task: `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC`.
/// Revisit when: `T-Q-ATLAS-ROUTING-ADAPTER-SEAM-AND-PRODUCER-PROVENANCE` splits
/// shared envelope, prompt, and process primitives out of `symbiote-adapter-cli`.
/// This list is a shrinking ratchet: any new lateral edge fails `cargo xtask verify`,
/// and any resolved entry fails until pruned here.
const LATERAL_TIER_DEBT_ALLOWLIST: &[(&str, &str)] =
    &[("symbiote-adapter-llm", "symbiote-adapter-cli")];

/// Enforce `[package.metadata.symbiote] tier = <0..=5>` across all workspace
/// members and verify strictly downward dependency direction (`dep.tier < pkg.tier`)
/// outside explicit intra-tier design edges and the shrinking lateral debt allowlist.
pub(crate) fn check_crate_tier_dependencies(repo_root: &Path) -> Result<(), String> {
    check_crate_tier_dependencies_with(
        repo_root,
        ALLOWED_INTRA_TIER_DESIGN_EDGES,
        LATERAL_TIER_DEBT_ALLOWLIST,
    )
}

struct CrateTierManifest {
    package_name: String,
    tier: u8,
    deps: Vec<String>,
}

fn parse_crate_tier_manifest(
    manifest_path: &Path,
    workspace_deps: &toml::Table,
) -> Result<CrateTierManifest, String> {
    let content = fs::read_to_string(manifest_path)
        .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
    let parsed: toml::Table = toml::from_str(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
    let package = parsed.get("package").and_then(toml::Value::as_table);
    let pkg_name = package
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("missing `[package] name` in `{}`", manifest_path.display()))?;

    let tier_val = package
        .and_then(|pkg| pkg.get("metadata"))
        .and_then(toml::Value::as_table)
        .and_then(|meta| meta.get("symbiote"))
        .and_then(toml::Value::as_table)
        .and_then(|sym| sym.get("tier"))
        .ok_or_else(|| {
            format!(
                "package `{pkg_name}` ({}) is missing `[package.metadata.symbiote] tier`",
                manifest_path.display(),
            )
        })?;
    let tier_i64 = tier_val.as_integer().ok_or_else(|| {
        format!(
            "package `{pkg_name}` ({}) `[package.metadata.symbiote] tier` must be an integer in 0..={MAX_SYMBIOTE_CRATE_TIER}",
            manifest_path.display(),
        )
    })?;
    let tier = u8::try_from(tier_i64)
        .ok()
        .filter(|&t| t <= MAX_SYMBIOTE_CRATE_TIER)
        .ok_or_else(|| {
            format!(
                "package `{pkg_name}` ({}) `[package.metadata.symbiote] tier = {tier_i64}` is out of range (expected 0..={MAX_SYMBIOTE_CRATE_TIER})",
                manifest_path.display(),
            )
        })?;

    let mut deps = Vec::new();
    collect_normal_dep_packages(&parsed, workspace_deps, &mut deps);
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                collect_normal_dep_packages(target_tbl, workspace_deps, &mut deps);
            }
        }
    }

    Ok(CrateTierManifest { package_name: pkg_name.to_owned(), tier, deps })
}

fn check_crate_tier_dependencies_with(
    repo_root: &Path,
    design_intra_tier_edges: &[(&str, &str)],
    debt_allowlist: &[(&str, &str)],
) -> Result<(), String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let root_toml = fs::read_to_string(&root_manifest)
        .map_err(|err| format!("failed to read `{}`: {err}", root_manifest.display()))?;
    let root_table: toml::Table = toml::from_str(&root_toml)
        .map_err(|err| format!("failed to parse `{}`: {err}", root_manifest.display()))?;
    let workspace_deps = crate::parse_workspace_dependencies(&root_toml)?;
    let manifest_paths = discover_workspace_member_manifests(repo_root, &root_table)?;

    let mut pkg_tiers: BTreeMap<String, u8> = BTreeMap::new();
    let mut pkg_deps: BTreeMap<String, (PathBuf, Vec<String>)> = BTreeMap::new();

    for manifest_path in manifest_paths {
        let info = parse_crate_tier_manifest(&manifest_path, &workspace_deps)?;
        pkg_tiers.insert(info.package_name.clone(), info.tier);
        pkg_deps.insert(info.package_name, (manifest_path, info.deps));
    }

    let design_set: BTreeSet<(&str, &str)> = design_intra_tier_edges.iter().copied().collect();
    let debt_set: BTreeSet<(&str, &str)> = debt_allowlist.iter().copied().collect();
    let mut seen_design: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut seen_debt: BTreeSet<(&str, &str)> = BTreeSet::new();

    for (from_pkg, (manifest_path, deps)) in &pkg_deps {
        let Some(&from_tier) = pkg_tiers.get(from_pkg) else {
            continue;
        };
        for to_pkg in deps {
            let Some(&to_tier) = pkg_tiers.get(to_pkg) else {
                continue;
            };
            if from_tier == 0 {
                return Err(format!(
                    "Tier 0 package `{from_pkg}` ({}) must not depend on workspace package `{to_pkg}` (tier {to_tier})",
                    manifest_path.display(),
                ));
            }
            if to_tier > from_tier {
                return Err(format!(
                    "upward tier dependency violation: `{from_pkg}` (tier {from_tier}, {}) depends on `{to_pkg}` (tier {to_tier})",
                    manifest_path.display(),
                ));
            }
            if to_tier == from_tier {
                let edge = (from_pkg.as_str(), to_pkg.as_str());
                if design_set.contains(&edge) {
                    seen_design.insert(edge);
                } else if debt_set.contains(&edge) {
                    seen_debt.insert(edge);
                } else {
                    return Err(format!(
                        "forbidden lateral tier dependency: `{from_pkg}` (tier {from_tier}, {}) depends on `{to_pkg}` (tier {to_tier})",
                        manifest_path.display(),
                    ));
                }
            }
        }
    }

    for &(from_pkg, to_pkg) in design_intra_tier_edges {
        if !seen_design.contains(&(from_pkg, to_pkg)) {
            return Err(format!(
                "stale `ALLOWED_INTRA_TIER_DESIGN_EDGES` entry `{from_pkg} -> {to_pkg}` no longer exists as a same-tier dependency"
            ));
        }
    }

    for &(from_pkg, to_pkg) in debt_allowlist {
        if !seen_debt.contains(&(from_pkg, to_pkg)) {
            return Err(format!(
                "stale `LATERAL_TIER_DEBT_ALLOWLIST` entry `{from_pkg} -> {to_pkg}` is resolved and must be removed"
            ));
        }
    }

    Ok(())
}

fn collect_normal_dep_packages(
    table: &toml::Table,
    workspace_deps: &toml::Table,
    out: &mut Vec<String>,
) {
    let Some(deps) = table.get("dependencies").and_then(toml::Value::as_table) else {
        return;
    };
    for (dep_key, dep_val) in deps {
        let pkg = resolve_dep_package_from_spec(dep_key, dep_val, workspace_deps, true);
        out.push(pkg);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        CONTEXT_SENSITIVE_SYNONYMS, GlossaryScope, check_gherkin_no_implementation_leakage,
        check_gherkin_scenario_tag_parity, check_glossary_forbidden_synonyms,
        check_no_load_snapshot_unwrap_or_default, check_no_oracle_fingerprint_sort,
        check_no_oracle_fingerprint_sort_in_source, check_no_personal_paths,
        check_skills_artifacts, check_tests_before_proptests,
        check_tests_before_proptests_in_source, check_verin_crates_enable_verus_with_allowlist,
        check_verus_feature_forwarding, extract_gherkin_step_text, extract_relative_markdown_links,
        extract_rust_doc_comment_line, extract_scenario_tags,
        find_gherkin_implementation_leakage_in_step, find_glossary_synonym_in_line,
        find_load_snapshot_unwrap_or_default, find_personal_path_in_line,
        parse_crate_verus_manifest, parse_glossary_forbidden_synonyms, parse_skill_frontmatter,
    };

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    const MAX_TEMP_DIR_ATTEMPTS: usize = 64;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Result<Self, String> {
            Self::create_in(&std::env::temp_dir(), label, &TEMP_COUNTER, MAX_TEMP_DIR_ATTEMPTS)
        }

        fn create_in(
            base: &Path,
            label: &str,
            counter: &AtomicU64,
            max_attempts: usize,
        ) -> Result<Self, String> {
            let pid = std::process::id();
            for _ in 0..max_attempts {
                let id = counter.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("symbiote-xtask-{label}-{pid}-{id}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Ok(Self { path }),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(format!(
                            "failed to create temp dir `{}`: {err}",
                            path.display()
                        ));
                    }
                }
            }
            Err(format!(
                "failed to create exclusive temp dir under `{}` after {max_attempts} attempts",
                base.display()
            ))
        }

        fn write(&self, rel: &str, content: &str) -> Result<(), String> {
            let target = self.path.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    format!("failed to create parent `{}`: {err}", parent.display())
                })?;
            }
            fs::write(&target, content)
                .map_err(|err| format!("failed to write `{}`: {err}", target.display()))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    #[test]
    fn context_sensitive_list_is_sorted_for_binary_search() {
        for pair in CONTEXT_SENSITIVE_SYNONYMS.windows(2) {
            assert!(pair[0] < pair[1], "unsorted entry: `{}` >= `{}`", pair[0], pair[1]);
        }
    }

    #[test]
    fn parses_forbidden_synonyms_from_glossary_markdown() -> Result<(), String> {
        let md = "\
| Term | Role | Scope | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `core` | Append-only history. | `ledger`, `journal`, `audit_trail` |
| `Token` | Noun | `core` | Colored mark. | `message`, `envelope` |
| `Proposal` | Noun | `core` | Input claim. | `request`, `envelope` |
| `ChildEnvPolicy` | Noun | `adapter-cli` | Env policy. | `env_whitelist` |
";
        let scoped = parse_glossary_forbidden_synonyms(md)?;
        let core = scoped.get(&GlossaryScope::Core).ok_or("missing core scope")?;
        assert_eq!(core.get("ledger").map(Vec::as_slice), Some(&["EventLog".to_owned()][..]));
        assert_eq!(core.get("audit_trail").map(Vec::as_slice), Some(&["EventLog".to_owned()][..]));
        assert_eq!(
            core.get("envelope").map(Vec::as_slice),
            Some(&["Token".to_owned(), "Proposal".to_owned()][..])
        );
        let adapter_cli =
            scoped.get(&GlossaryScope::AdapterCli).ok_or("missing adapter-cli scope")?;
        assert_eq!(
            adapter_cli.get("env_whitelist").map(Vec::as_slice),
            Some(&["ChildEnvPolicy".to_owned()][..])
        );
        Ok(())
    }

    #[test]
    fn parse_glossary_rejects_missing_scope_unknown_scope_and_duplicate_terms() {
        let missing_scope = "\
| Term | Role | Definition | Forbidden Synonyms |
| --- | --- | --- | --- |
| `EventLog` | Noun | History. | `ledger` |
";
        assert!(parse_glossary_forbidden_synonyms(missing_scope).is_err());

        let bad_scope = "\
| Term | Role | Scope | Definition | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `unknown` | History. | `ledger` |
";
        assert!(parse_glossary_forbidden_synonyms(bad_scope).is_err());

        let dup_term = "\
| Term | Role | Scope | Definition | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `core` | History. | `ledger` |
| `EventLog` | Noun | `runtime` | Duplicate. | `journal` |
";
        assert!(parse_glossary_forbidden_synonyms(dup_term).is_err());
    }

    #[test]
    fn glossary_synonym_matching_catches_unambiguous_leaks_and_skips_valid_identifiers()
    -> Result<(), String> {
        let md = "\
| Term | Role | Scope | Definition | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `EventLog` | Noun | `core` | History. | `ledger`, `journal`, `audit_trail` |
| `Terminal` | Noun | `core` | Endpoint. | `dead_end`, `drop_sink` |
| `Context` | Noun | `core` | Items. | `prompt`, `memory`, `bag` |
| `SessionDisposition` | Noun | `core` | Output. | `sched_result`, `status` |
| `Fact` | Noun | `core` | Event. | `entry`, `record` |
| `PetriNet` | Noun | `core` | Net. | `graph`, `dag` |
";
        let scoped = parse_glossary_forbidden_synonyms(md)?;
        let synonyms = scoped.get(&GlossaryScope::Core).ok_or("missing core scope")?;

        assert_eq!(
            find_glossary_synonym_in_line("Append facts to the ledger.", synonyms),
            Some(("ledger".to_owned(), "EventLog".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Record in `audit_trail` store.", synonyms),
            Some(("audit_trail".to_owned(), "EventLog".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Route to a dead_end place.", synonyms),
            Some(("dead_end".to_owned(), "Terminal".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Keep Context in memory.", synonyms),
            Some(("memory".to_owned(), "Context".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Render the prompt text.", synonyms),
            Some(("prompt".to_owned(), "Context".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Build an acyclic DAG.", synonyms),
            Some(("dag".to_owned(), "PetriNet".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Return sched_result value.", synonyms),
            Some(("sched_result".to_owned(), "SessionDisposition".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Write to the LEDGER store.", synonyms),
            Some(("ledger".to_owned(), "EventLog".to_owned()))
        );

        // Zero false positives on valid Rust identifiers, hyphenated compounds, and qualified paths.
        assert_eq!(
            find_glossary_synonym_in_line("Check ArtifactStatus and CausalRecord.", synonyms),
            None
        );
        assert_eq!(find_glossary_synonym_in_line("Pure in-memory PatternCatalog.", synonyms), None);
        assert_eq!(
            find_glossary_synonym_in_line("Use dag-chart and WorkflowGraph.", synonyms),
            None
        );
        assert_eq!(find_glossary_synonym_in_line("See crate::ledger::Helper.", synonyms), None);
        Ok(())
    }

    #[test]
    fn extracts_only_triple_slash_and_inner_doc_comments() {
        assert_eq!(extract_rust_doc_comment_line("/// Hello"), Some(" Hello"));
        assert_eq!(extract_rust_doc_comment_line("  //! Module doc"), Some(" Module doc"));
        assert_eq!(extract_rust_doc_comment_line("//// Not a doc comment"), None);
        assert_eq!(extract_rust_doc_comment_line("// Regular comment"), None);
        assert_eq!(extract_rust_doc_comment_line("let ledger = 1;"), None);
    }

    #[test]
    fn glossary_check_rejects_feature_and_docstring_leaks() -> Result<(), String> {
        let dir = TempDir::new("glossary")?;
        dir.write(
            "spec/GLOSSARY.md",
            "| Term | Role | Scope | Def | Forbidden Synonyms |\n| --- | --- | --- | --- | --- |\n| `EventLog` | Noun | `core` | History. | `ledger` |\n",
        )?;
        dir.write("spec/features/event-log.feature", "Feature: EventLog\n  Scenario: Admit\n")?;
        dir.write(
            "crates/symbiote-event-log/src/lib.rs",
            "/// Clean EventLog doc.\npub struct Demo;\n",
        )?;
        assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));

        dir.write(
            "crates/symbiote-event-log/src/lib.rs",
            "/// Writes to the ledger.\npub struct Demo;\n",
        )?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write(
            "crates/symbiote-event-log/src/lib.rs",
            "//! Module ledger docs.\npub struct Demo;\n",
        )?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write(
            "crates/symbiote-event-log/src/lib.rs",
            "/// Clean EventLog doc.\npub struct Demo;\n",
        )?;
        dir.write("spec/features/event-log.feature", "Feature: Bad\n  Given a ledger\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write("spec/GLOSSARY.md", "# Empty glossary\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        Ok(())
    }

    #[test]
    fn glossary_scope_rejects_dag_in_petri_and_accepts_dag_in_plan() -> Result<(), String> {
        let dir = TempDir::new("glossary-scoped")?;
        dir.write(
            "spec/GLOSSARY.md",
            "\
| Term | Role | Scope | Def | Forbidden Synonyms |
| --- | --- | --- | --- | --- |
| `PetriNet` | Noun | `core` | Net. | `dag` |
| `Context` | Noun | `core` | Context. | `prompt` |
| `Pattern` | Noun | `atlas` | Pattern. | `template` |
| `PlanTask` | Noun | `plan` | Task. | `plan_item` |
| `ChildEnvPolicy` | Noun | `adapter-cli` | Env policy. | `env_whitelist` |
| `Runtime` | Noun | `runtime` | Runtime. | `engine` |
",
        )?;
        // `dag` is allowed in `symbiote-plan` and `plan.feature`; `prompt` is allowed in `adapter-cli`.
        dir.write("spec/features/plan.feature", "Feature: TaskGraph\n  Rule: Acyclic DAG\n")?;
        dir.write(
            "crates/symbiote-plan/src/lib.rs",
            "/// Validates an acyclic DAG.\npub struct G;\n",
        )?;
        dir.write(
            "crates/symbiote-adapter-cli/src/lib.rs",
            "/// Builds a CLI prompt.\npub struct P;\n",
        )?;
        dir.write("crates/symbiote-petri/src/lib.rs", "/// Clean PetriNet doc.\npub struct N;\n")?;
        assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));

        // `dag` in `crates/symbiote-petri` doc comments must be rejected.
        dir.write("crates/symbiote-petri/src/lib.rs", "/// Builds a Petri DAG.\npub struct N;\n")?;
        let petri_err = check_glossary_forbidden_synonyms(&dir.path)
            .err()
            .ok_or("expected `dag` rejection in `crates/symbiote-petri`")?;
        assert!(petri_err.contains("`dag`"), "unexpected error: {petri_err}");

        // Restore petri; crate-local `adapter-cli` synonym rejected in adapter-cli, allowed in petri.
        dir.write(
            "crates/symbiote-petri/src/lib.rs",
            "/// Uses env_whitelist note.\npub struct N;\n",
        )?;
        assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));
        dir.write(
            "crates/symbiote-adapter-cli/src/lib.rs",
            "/// Uses env_whitelist.\npub struct P;\n",
        )?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Restore adapter-cli; `plan` synonym rejected in `symbiote-plan` and `apps/symbiote`, allowed in `symbiote-atlas`.
        dir.write(
            "crates/symbiote-adapter-cli/src/lib.rs",
            "/// Builds a CLI prompt.\npub struct P;\n",
        )?;
        dir.write(
            "crates/symbiote-atlas/src/lib.rs",
            "/// Mentions plan_item safely.\npub struct A;\n",
        )?;
        assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));
        dir.write("apps/symbiote/src/lib.rs", "/// Uses plan_item.\npub struct App;\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        // Restore app; `atlas` synonym rejected in `symbiote-atlas`, allowed in `symbiote-plan`.
        dir.write("apps/symbiote/src/lib.rs", "/// Clean app doc.\npub struct App;\n")?;
        dir.write(
            "crates/symbiote-plan/src/lib.rs",
            "/// Renders a YAML template DAG.\npub struct G;\n",
        )?;
        assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));
        dir.write(
            "crates/symbiote-atlas/src/lib.rs",
            "/// Renders a workflow template.\npub struct A;\n",
        )?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        Ok(())
    }

    #[test]
    fn personal_path_detector_matches_user_home_prefixes_only() {
        let mac_path = concat!("let p = \"", "/", "Users", "/alice/project\";");
        let linux_path = concat!("let p = \"", "/", "home", "/bob/project\";");

        assert_eq!(find_personal_path_in_line(mac_path), Some(concat!("/", "Users", "/")));
        assert_eq!(find_personal_path_in_line(linux_path), Some(concat!("/", "home", "/")));
        assert_eq!(find_personal_path_in_line("let p = \"/usr/local/bin/rti\";"), None);
        assert_eq!(find_personal_path_in_line("let p = \"../relative/path\";"), None);
        assert_eq!(find_personal_path_in_line("export RTI_BIN=\"${RTI_BIN:-rti}\""), None);
    }

    #[test]
    fn personal_path_check_rejects_leaks_across_all_checked_roots() -> Result<(), String> {
        let dir = TempDir::new("personal-paths")?;
        dir.write("crates/demo/src/lib.rs", "pub const BIN: &str = \"rti\";\n")?;
        dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
        dir.write("spec/features/demo.feature", "Feature: Demo\n")?;
        dir.write("xtask/src/main.rs", "fn main() {}\n")?;
        assert_eq!(check_no_personal_paths(&dir.path), Ok(()));

        let mac_leak = concat!("const P: &str = \"", "/", "Users", "/alice/bin\";\n");
        let linux_leak = concat!("const P: &str = \"", "/", "home", "/bob/bin\";\n");

        for (rel, payload) in [
            ("crates/demo/src/lib.rs", mac_leak),
            ("apps/cli/src/main.rs", linux_leak),
            ("spec/features/demo.feature", mac_leak),
            ("xtask/src/main.rs", linux_leak),
        ] {
            let clean = TempDir::new("personal-path-case")?;
            clean.write(rel, payload)?;
            assert!(
                check_no_personal_paths(&clean.path).is_err(),
                "expected personal-path error for `{rel}`"
            );
        }

        Ok(())
    }

    #[test]
    fn tests_before_proptests_accepts_valid_layouts_and_ignores_literals() {
        let valid_top_level = "\
fn f<'a>(s: &'a str) -> char {
    let _ = \"mod proptests {} mod tests {}\";
    let _ = r#\"mod proptests {} mod tests {}\"#;
    // mod proptests {} mod tests {}
    /* nested /* mod proptests {} */ mod tests {} */
    '{'
}
#[cfg(test)]
mod tests {}
#[cfg(test)]
mod proptests {}
";
        assert_eq!(check_tests_before_proptests_in_source(valid_top_level), Ok(()));

        let sibling_modules = "\
mod alpha {
    mod tests {}
    mod proptests {}
}
mod beta {
    mod tests {}
    mod proptests {}
}
";
        assert_eq!(check_tests_before_proptests_in_source(sibling_modules), Ok(()));

        let nested_different_levels = "\
mod proptests {
    mod tests {}
}
";
        assert_eq!(check_tests_before_proptests_in_source(nested_different_levels), Ok(()));
        assert_eq!(check_tests_before_proptests_in_source("mod tests; mod proptests;"), Ok(()));
        assert_eq!(check_tests_before_proptests_in_source("mod proptests {}"), Ok(()));
    }

    #[test]
    fn tests_before_proptests_rejects_reversed_order_at_same_lexical_level() {
        let reversed_top = "\
#[cfg(test)]
mod proptests {}

#[cfg(test)]
mod tests {}
";
        assert_eq!(check_tests_before_proptests_in_source(reversed_top), Err((2, 5)));

        let reversed_nested = "\
mod inner {
    mod proptests {}
    mod tests {}
}
";
        assert_eq!(check_tests_before_proptests_in_source(reversed_nested), Err((2, 3)));

        let reversed_same_line = "mod proptests {} mod tests {}";
        assert_eq!(check_tests_before_proptests_in_source(reversed_same_line), Err((1, 1)));

        let reversed_external = "mod proptests;\nmod tests;\n";
        assert_eq!(check_tests_before_proptests_in_source(reversed_external), Err((1, 2)));
    }

    #[test]
    fn tests_before_proptests_scans_crates_and_apps_trees() -> Result<(), String> {
        let dir = TempDir::new("mod-order")?;
        dir.write("crates/demo/src/lib.rs", "mod tests {}\nmod proptests {}\n")?;
        dir.write("apps/cli/src/main.rs", "mod tests {}\nmod proptests {}\n")?;
        assert_eq!(check_tests_before_proptests(&dir.path), Ok(()));

        dir.write("apps/cli/src/main.rs", "mod proptests {}\nmod tests {}\n")?;
        assert!(check_tests_before_proptests(&dir.path).is_err());

        Ok(())
    }

    #[test]
    fn parses_single_and_multiline_verus_manifest_features() -> Result<(), String> {
        let toml = r#"
[package]
name = "symbiote-sim"

[package.metadata.verus]
verify = true # enabled

[features]
default = []
verus = [
    "verin/verus",
    # forwarded workspace crates
    "symbiote-petri/verus",
    "petri_alias?/verus",
    "dep:vstd",
]

[dependencies]
symbiote-petri = { path = "../symbiote-petri", default-features = false }
petri_alias = { package = "symbiote-atlas", path = "../symbiote-atlas", optional = true }

[dev-dependencies]
symbiote-kernel = { path = "../symbiote-kernel" }
"#;
        let parsed = parse_crate_verus_manifest(toml, &toml::Table::new())?;
        assert_eq!(parsed.package_name, "symbiote-sim");
        assert!(parsed.verus_verified);
        assert_eq!(
            parsed.verus_candidate_deps,
            vec![
                ("petri_alias".to_owned(), "symbiote-atlas".to_owned(), false),
                ("symbiote-petri".to_owned(), "symbiote-petri".to_owned(), false),
            ]
        );
        assert_eq!(
            parsed.verus_feature_entries,
            Some(vec![
                "verin/verus".to_owned(),
                "symbiote-petri/verus".to_owned(),
                "petri_alias?/verus".to_owned(),
                "dep:vstd".to_owned(),
            ])
        );

        let dotted = r#"
package.name = "symbiote-dotted"
package.metadata.verus.verify = true
features.verus = ["ctx/verus"]
dependencies.ctx.package = "symbiote-context"
[target.'cfg(unix)'.dependencies]
petri = { package = "symbiote-petri", path = "../symbiote-petri" }
"#;
        let parsed_dotted = parse_crate_verus_manifest(dotted, &toml::Table::new())?;
        assert_eq!(parsed_dotted.package_name, "symbiote-dotted");
        assert!(parsed_dotted.verus_verified);
        assert_eq!(
            parsed_dotted.verus_candidate_deps,
            vec![
                ("ctx".to_owned(), "symbiote-context".to_owned(), false),
                ("petri".to_owned(), "symbiote-petri".to_owned(), false),
            ]
        );
        assert!(
            parse_crate_verus_manifest("[package\nname = \"bad\"\n", &toml::Table::new()).is_err()
        );
        Ok(())
    }

    #[test]
    fn verus_feature_forwarding_enforces_cross_crate_forwarding() -> Result<(), String> {
        let dir = TempDir::new("verus-forwarding")?;
        dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")?;
        dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"dep:vstd\"]\n",
        )?;
        dir.write(
            "crates/symbiote-unverified/Cargo.toml",
            "[package]\nname = \"symbiote-unverified\"\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\n    \"verin/verus\",\n    \"symbiote-petri/verus\",\n    \"dep:vstd\",\n]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\nsymbiote-unverified = { path = \"../symbiote-unverified\" }\n[dev-dependencies]\nsymbiote-extra = { path = \"../symbiote-extra\" }\n",
        )?;
        dir.write(
            "crates/symbiote-extra/Cargo.toml",
            "[package]\nname = \"symbiote-extra\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n",
        )?;
        assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

        // Removing `"symbiote-petri/verus"` from a verified downstream crate must fail.
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"dep:vstd\"]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
        assert!(check_verus_feature_forwarding(&dir.path).is_err());

        // Missing `[features] verus` altogether must also fail.
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
        assert!(check_verus_feature_forwarding(&dir.path).is_err());

        // Optional weak forwarding (`?/verus`) and renamed dependencies are accepted when present.
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"petri?/verus\"]\n[dependencies]\npetri = { package = \"symbiote-petri\", path = \"../symbiote-petri\", optional = true }\n",
        )?;
        assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

        // Workspace-inherited renamed `symbiote-*` and `verin` dependencies must also forward `/verus`.
        dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin_ws = { package = \"verin\", version = \"0.0.0\" }\npetri_ws = { package = \"symbiote-petri\", path = \"crates/symbiote-petri\" }\n",
        )?;
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
        assert!(check_verus_feature_forwarding(&dir.path).is_err());

        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"petri_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
        assert!(check_verus_feature_forwarding(&dir.path).is_err());

        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin_ws/verus\", \"petri_ws/verus\"]\n[dependencies]\nverin_ws = { workspace = true }\npetri_ws = { workspace = true }\n",
        )?;
        assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

        Ok(())
    }

    #[test]
    fn verus_feature_forwarding_ignores_differing_directory_basename() -> Result<(), String> {
        let dir = TempDir::new("verus-forwarding-dir-mismatch")?;
        dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nsymbiote-petri = { path = \"crates/symbiote-storage\" }\n",
        )?;
        dir.write(
            "crates/symbiote-storage/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n",
        )?;

        // Workspace-inherited dependency whose directory basename differs from package name.
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nsymbiote-petri = { workspace = true }\n",
        )?;
        let ws_err = check_verus_feature_forwarding(&dir.path)
            .err()
            .ok_or_else(|| "expected missing forwarding failure for workspace dep".to_owned())?;
        assert!(ws_err.contains("symbiote-petri/verus"), "unexpected error: {ws_err}");

        // Direct path dependency whose directory basename differs from package name.
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-storage\" }\n",
        )?;
        let path_err = check_verus_feature_forwarding(&dir.path)
            .err()
            .ok_or_else(|| "expected missing forwarding failure for path dep".to_owned())?;
        assert!(path_err.contains("symbiote-petri/verus"), "unexpected error: {path_err}");

        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            "[package]\nname = \"symbiote-atlas\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"symbiote-petri/verus\"]\n[dependencies]\nsymbiote-petri = { workspace = true }\n",
        )?;
        assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
        Ok(())
    }

    #[test]
    fn verus_feature_forwarding_enforces_full_verin_package_family() -> Result<(), String> {
        let dir = TempDir::new("verus-forwarding-verin-family")?;
        dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")?;

        for (label, dep_line, expected_feature) in [
            (
                "verin-core without .git suffix",
                "verin-core = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }",
                "verin-core/verus",
            ),
            (
                "verin-macros local path",
                "verin-macros = { path = \"../verin-macros\" }",
                "verin-macros/verus",
            ),
            (
                "renamed verin-macros-impl",
                "vmi = { package = \"verin-macros-impl\", path = \"../verin-macros-impl\" }",
                "vmi/verus",
            ),
            (
                "custom alias from dkubb/verin git url without .git",
                "v_custom = { git = \"https://github.com/dkubb/verin\" }",
                "v_custom/verus",
            ),
        ] {
            dir.write(
                "crates/symbiote-petri/Cargo.toml",
                &format!(
                    "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = {{ version = \"0.0.0\" }}\n{dep_line}\n"
                ),
            )?;
            let err = check_verus_feature_forwarding(&dir.path)
                .err()
                .ok_or_else(|| format!("expected forwarding error for `{label}`"))?;
            assert!(
                err.contains(expected_feature),
                "case `{label}` expected `{expected_feature}`, got: {err}"
            );

            dir.write(
                "crates/symbiote-petri/Cargo.toml",
                &format!(
                    "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"{expected_feature}\"]\n[dependencies]\nverin = {{ version = \"0.0.0\" }}\n{dep_line}\n"
                ),
            )?;
            assert_eq!(
                check_verus_feature_forwarding(&dir.path),
                Ok(()),
                "case `{label}` should pass once `{expected_feature}` is forwarded"
            );
        }

        Ok(())
    }

    #[test]
    fn workspace_member_discovery_covers_explicit_tools_member_and_path_deps() -> Result<(), String>
    {
        const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
        let dir = TempDir::new("workspace-member-discovery")?;
        dir.write(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"crates/*\", \"tools/example\"]\nexclude = [\"xtask\", \"tools/excluded\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
        dir.write(
            "xtask/Cargo.toml",
            &format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
        dir.write(
            "docs/verification.md",
            &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
        )?;
        dir.write(
            "docs/verin-feature-requests.md",
            &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
        )?;
        dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
        dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
        dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { workspace = true }\n",
        )?;
        // Excluded crate with bad verin pin must be ignored because `[workspace].exclude` skips it.
        dir.write(
            "tools/excluded/Cargo.toml",
            "[package]\nname = \"excluded-tool\"\n[dependencies]\nverin = { path = \"../local-verin\" }\n",
        )?;

        // Explicit member `tools/example` missing `verin/verus` forwarding must fail forwarding check.
        dir.write(
            "tools/example/Cargo.toml",
            "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = []\n[dependencies]\nverin = { workspace = true }\n",
        )?;
        let fwd_err = check_verus_feature_forwarding(&dir.path)
            .err()
            .ok_or_else(|| "expected tools/example to fail verus forwarding".to_owned())?;
        assert!(fwd_err.contains("symbiote-example"), "unexpected error: {fwd_err}");

        // Explicit member `tools/example` with inline verin pin must fail pin parity check.
        dir.write(
            "tools/example/Cargo.toml",
            &format!(
                "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
        assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
        let pin_err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| "expected tools/example to fail verin pin parity".to_owned())?;
        assert!(pin_err.contains("tools/example"), "unexpected error: {pin_err}");

        // Implicit in-tree non-excluded path dependency from `tools/example` is also discovered.
        dir.write(
            "tools/example/Cargo.toml",
            "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"symbiote-implicit/verus\"]\n[dependencies]\nverin = { workspace = true }\nsymbiote-implicit = { path = \"../implicit-helper\" }\n",
        )?;
        dir.write(
            "tools/implicit-helper/Cargo.toml",
            "[package]\nname = \"symbiote-implicit\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = []\n[dependencies]\nverin = { path = \"../local-verin\" }\n",
        )?;
        let implicit_fwd_err = check_verus_feature_forwarding(&dir.path)
            .err()
            .ok_or_else(|| "expected implicit path dep to fail verus forwarding".to_owned())?;
        assert!(
            implicit_fwd_err.contains("symbiote-implicit"),
            "unexpected error: {implicit_fwd_err}"
        );
        let implicit_pin_err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| "expected implicit path dep to fail verin pin parity".to_owned())?;
        assert!(
            implicit_pin_err.contains("implicit-helper"),
            "unexpected error: {implicit_pin_err}"
        );

        dir.write(
            "tools/implicit-helper/Cargo.toml",
            "[package]\nname = \"symbiote-implicit\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { workspace = true }\n",
        )?;
        assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
        assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));
        Ok(())
    }

    #[test]
    fn load_snapshot_default_detector_catches_single_and_multiline_calls() {
        assert_eq!(
            find_load_snapshot_unwrap_or_default(
                "let s = store.load_snapshot().unwrap_or_default();"
            ),
            Some(1)
        );
        let multiline =
            "let s = coord\n    .store()\n    .load_snapshot()\n    .unwrap_or_default();\n";
        assert_eq!(find_load_snapshot_unwrap_or_default(multiline), Some(3));

        let safe = concat!(
            "// coord.store().load_snapshot().unwrap_or_default();\n",
            "let note = \".load_snapshot().unwrap_or_default()\";\n",
            "let snap = coord.store().load_snapshot()?;\n",
        );
        assert_eq!(find_load_snapshot_unwrap_or_default(safe), None);
    }

    #[test]
    fn load_snapshot_default_check_scans_crates_and_apps() -> Result<(), String> {
        let dir = TempDir::new("load-snapshot")?;
        dir.write(
            "crates/demo/src/lib.rs",
            "fn ok(s: &S) -> Result<T, E> { s.load_snapshot() }\n",
        )?;
        dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
        assert_eq!(check_no_load_snapshot_unwrap_or_default(&dir.path), Ok(()));

        dir.write(
            "apps/cli/src/main.rs",
            "fn bad(s: &S) { let _ = s.load_snapshot().unwrap_or_default(); }\n",
        )?;
        assert!(check_no_load_snapshot_unwrap_or_default(&dir.path).is_err());
        Ok(())
    }

    #[test]
    fn oracle_fingerprint_sort_check_rejects_sort_inside_from_view_only() -> Result<(), String> {
        let clean = "\
impl StateFingerprint {
    pub fn from_view(view: &ExecutionView<'_>) -> Self {
        // Never call items.sort() or items.sort_unstable() here.
        let _ = \"items.sort()\";
        Self { items: view.items() }
    }
    pub fn helper(mut xs: Vec<u32>) -> Vec<u32> {
        xs.sort();
        xs
    }
}
";
        assert_eq!(check_no_oracle_fingerprint_sort_in_source(clean), Ok(()));

        for bad_call in [
            "xs.sort();",
            "xs.sort_unstable();",
            "xs.sort_by(|a, b| a.cmp(b));",
            "xs.sort_unstable_by_key(|x| *x);",
        ] {
            let bad = format!(
                "impl StateFingerprint {{\n    pub fn from_view() -> Self {{\n        {bad_call}\n        Self\n    }}\n}}\n"
            );
            assert!(
                check_no_oracle_fingerprint_sort_in_source(&bad).is_err(),
                "expected failure for `{bad_call}`"
            );
        }

        assert!(check_no_oracle_fingerprint_sort_in_source("struct Other;").is_err());

        let dir = TempDir::new("oracle-sort")?;
        dir.write("crates/symbiote-sim/src/oracle.rs", clean)?;
        assert_eq!(check_no_oracle_fingerprint_sort(&dir.path), Ok(()));

        dir.write(
            "crates/symbiote-sim/src/oracle.rs",
            "impl StateFingerprint { pub fn from_view() { xs.sort_unstable(); } }\n",
        )?;
        assert!(check_no_oracle_fingerprint_sort(&dir.path).is_err());
        Ok(())
    }

    #[test]
    fn skills_frontmatter_and_link_extractors_handle_block_scalars_and_code_blocks()
    -> Result<(), String> {
        let valid_md = "\
---
name: symbiote-demo
description: >-
  Demo skill for testing
  folded descriptions.
---

See [guide](references/guide.md#section) and [web](https://example.com).
Ignore `[fake](missing.md)`.

```markdown
[fenced](also-missing.md)
```
";
        let fm = parse_skill_frontmatter(valid_md)?;
        assert_eq!(fm.name, "symbiote-demo");
        assert_eq!(fm.description, "Demo skill for testing folded descriptions.");
        assert_eq!(
            extract_relative_markdown_links(valid_md),
            vec![(8, "references/guide.md".to_owned())]
        );

        assert!(parse_skill_frontmatter("# No frontmatter").is_err());
        assert!(parse_skill_frontmatter("---\nname: symbiote-demo\n---\n").is_err());
        assert!(parse_skill_frontmatter("---\ndescription: missing name\n---\n").is_err());
        assert!(parse_skill_frontmatter("---\nname: symbiote-demo\ndescription: ok\n").is_err());
        Ok(())
    }

    #[test]
    fn skills_artifact_check_enforces_naming_frontmatter_readme_and_links() -> Result<(), String> {
        let dir = TempDir::new("skills-ok")?;
        dir.write("skills/README.md", "| `symbiote-demo` | [entry](symbiote-demo/SKILL.md) |\n")?;
        dir.write(
            "skills/symbiote-demo/SKILL.md",
            "---\nname: symbiote-demo\ndescription: Demo skill.\n---\nSee [ref](references/a.md).\n",
        )?;
        dir.write("skills/symbiote-demo/references/a.md", "# A\n")?;
        assert_eq!(check_skills_artifacts(&dir.path), Ok(()));

        // Broken relative link must fail.
        dir.write(
            "skills/symbiote-demo/references/a.md",
            "Broken [missing](does-not-exist.md).\n",
        )?;
        assert!(check_skills_artifacts(&dir.path).is_err());

        // Restore valid link, break frontmatter name parity.
        dir.write("skills/symbiote-demo/references/a.md", "# A\n")?;
        dir.write(
            "skills/symbiote-demo/SKILL.md",
            "---\nname: symbiote-other\ndescription: Demo skill.\n---\n",
        )?;
        assert!(check_skills_artifacts(&dir.path).is_err());

        // Directory without `symbiote-` prefix must fail.
        let bad_prefix = TempDir::new("skills-prefix")?;
        bad_prefix.write(
            "skills/custom-skill/SKILL.md",
            "---\nname: custom-skill\ndescription: Bad prefix.\n---\n",
        )?;
        assert!(check_skills_artifacts(&bad_prefix.path).is_err());

        // Skill omitted from `skills/README.md` must fail.
        let missing_readme_ref = TempDir::new("skills-readme")?;
        missing_readme_ref.write("skills/README.md", "# Skills\n")?;
        missing_readme_ref.write(
            "skills/symbiote-demo/SKILL.md",
            "---\nname: symbiote-demo\ndescription: Demo.\n---\n",
        )?;
        assert!(check_skills_artifacts(&missing_readme_ref.path).is_err());

        Ok(())
    }

    #[test]
    fn verin_verus_ratchet_enforces_metadata_and_rejects_stale_allowlist() -> Result<(), String> {
        let dir = TempDir::new("verin-verus-ratchet")?;

        // Verified crate using `#[verin::domain]` passes.
        dir.write(
            "crates/symbiote-ok/Cargo.toml",
            "[package]\nname = \"symbiote-ok\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
        )?;
        dir.write(
            "crates/symbiote-ok/src/lib.rs",
            "#[verin::domain(1..=10)]\npub struct N(u8);\n",
        )?;

        // Plain crate whose only mention is in a doc comment passes.
        dir.write(
            "crates/symbiote-plain/Cargo.toml",
            "[package]\nname = \"symbiote-plain\"\nversion = \"0.0.0\"\n",
        )?;
        dir.write(
            "crates/symbiote-plain/src/lib.rs",
            "/// Mentions #[verin::domain(1..=10)] in docs only.\npub struct Plain;\n",
        )?;
        assert_eq!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]), Ok(()));

        // Unverified crate using `#[verin::model]` fails unless allowlisted.
        dir.write(
            "crates/symbiote-debt/Cargo.toml",
            "[package]\nname = \"symbiote-debt\"\nversion = \"0.0.0\"\n",
        )?;
        dir.write("crates/symbiote-debt/src/lib.rs", "#[verin::model]\npub struct M { x: u8 }\n")?;
        assert!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]).is_err());
        assert_eq!(
            check_verin_crates_enable_verus_with_allowlist(&dir.path, &["crates/symbiote-debt"]),
            Ok(())
        );

        // Enabling Verus on an allowlisted crate must fail until the stale entry is removed.
        dir.write(
            "crates/symbiote-debt/Cargo.toml",
            "[package]\nname = \"symbiote-debt\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
        )?;
        assert!(
            check_verin_crates_enable_verus_with_allowlist(&dir.path, &["crates/symbiote-debt"])
                .is_err()
        );
        assert_eq!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]), Ok(()));

        Ok(())
    }

    #[test]
    fn verin_verus_ratchet_handles_all_seven_ast_and_import_controls() -> Result<(), String> {
        let manifest_without_verus =
            "[package]\nname = \"symbiote-audit-example\"\nversion = \"0.0.0\"\n";

        // 1-4: Real Verin declarations MUST fail when `[package.metadata.verus] verify = true` is absent.
        let detected_cases = [
            ("direct", "#[verin::domain(1..=7)]\npub struct Count(u8);\n"),
            ("qualified", "#[::verin::domain(1..=7)]\npub struct Count(u8);\n"),
            ("import", "use verin::domain;\n#[domain(1..=7)]\npub struct Count(u8);\n"),
            ("alias", "use verin::domain as bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n"),
            ("crate_alias", "use verin as v;\n#[v::domain(1..=7)]\npub struct Count(u8);\n"),
            (
                "grouped_import",
                "use ::verin::{self as v, model as m};\n#[m]\npub struct M { x: u8 }\n",
            ),
            ("glob_import", "use verin::*;\n#[closed_set]\npub enum E { A }\n"),
            (
                "extern_crate_alias",
                "extern crate verin as v;\n#[v::closed_set]\npub enum E { A }\n",
            ),
            ("cfg_attr", "#[cfg_attr(all(), verin::domain(1..=7))]\npub struct Count(u8);\n"),
            ("prelude_glob", "use verin::prelude::*;\n#[domain(1..=7)]\npub struct Count(u8);\n"),
            ("prelude_qualified", "#[verin::prelude::domain(1..=7)]\npub struct Count(u8);\n"),
            ("prelude_model", "use verin::prelude as vp;\n#[vp::model]\npub struct M { x: u8 }\n"),
            ("raw_ident_attr", "#[verin::r#domain(1..=7)]\npub struct Count(u8);\n"),
            (
                "nested_mod_super_use",
                "use verin::domain as bounded;\nmod inner { use super::bounded; #[bounded(1..=7)] pub struct Count(u8); }\n",
            ),
            (
                "reexported_local_alias",
                "mod exports { pub use verin::domain as bounded; }\nuse exports::bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
            ),
            (
                "reexported_local_qualified_attr",
                "mod exports { pub use verin::domain as bounded; }\n#[exports::bounded(1..=7)]\npub struct Count(u8);\n",
            ),
            (
                "reexported_local_glob",
                "mod exports { pub use verin::domain as bounded; }\nuse exports::*;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
            ),
            (
                "reexported_nested_and_sibling",
                "mod exports { pub mod inner { pub use verin::domain as bounded; } }\nmod consumer { use super::exports::inner::bounded; #[bounded(1..=7)] pub struct Count(u8); }\n",
            ),
        ];

        for (label, src) in detected_cases {
            assert_eq!(
                super::source_uses_verin_macros(src),
                Ok(true),
                "expected `{label}` to be detected as using verin macros"
            );
            let dir = TempDir::new(&format!("verin-ctrl-{label}"))?;
            dir.write("crates/symbiote-audit-example/Cargo.toml", manifest_without_verus)?;
            dir.write("crates/symbiote-audit-example/src/lib.rs", src)?;
            assert!(
                check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]).is_err(),
                "expected `{label}` without verus metadata to fail ratchet"
            );
        }

        // 5-7 (+ raw strings, line comments, unrelated imports, module-scoped aliases):
        // Inert mentions MUST pass.
        let inert_cases = [
            ("block_comment", "/* #[verin::domain(1..=7)] */\npub struct Plain;\n"),
            (
                "nested_block_comment",
                "/* outer /* #[verin::model] */ #[verin::closed_set] */\npub struct Plain;\n",
            ),
            (
                "string",
                "pub const EXAMPLE: &str = \"#[verin::domain(1..=7)]\";\npub struct Plain;\n",
            ),
            (
                "raw_string",
                "pub const RAW: &str = r#\"#[::verin::domain(1..=7)]\"#;\npub struct Plain;\n",
            ),
            ("line_comment", "// #[verin::domain(1..=7)]\npub struct Plain;\n"),
            ("plain", "pub struct Plain;\n"),
            (
                "unrelated_import",
                "use other::verin::domain;\n#[domain(1..=7)]\npub struct Plain;\n",
            ),
            ("unimported_bare_attr", "#[domain(1..=7)]\npub struct Plain;\n"),
            (
                "submodule_reexport_does_not_leak_to_root",
                "pub mod exports { pub use verin::domain as test; }\n#[test]\nfn plain_test() {}\n",
            ),
        ];

        for (label, src) in inert_cases {
            assert_eq!(
                super::source_uses_verin_macros(src),
                Ok(false),
                "expected `{label}` to NOT false-positive as using verin macros"
            );
            let dir = TempDir::new(&format!("verin-inert-{label}"))?;
            dir.write("crates/symbiote-audit-example/Cargo.toml", manifest_without_verus)?;
            dir.write("crates/symbiote-audit-example/src/lib.rs", src)?;
            assert_eq!(
                check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]),
                Ok(()),
                "expected `{label}` without verus metadata to pass ratchet"
            );
        }

        Ok(())
    }

    #[test]
    fn verin_verus_ratchet_walks_const_and_static_initializers() {
        for (label, src) in [
            (
                "const_anon_block",
                "const _: () = { #[verin::domain(1..=7)] pub struct Count(u8); };\n",
            ),
            (
                "static_block",
                "static INIT: () = { use verin::model as m; #[m] pub struct M { x: u8 } };\n",
            ),
            (
                "impl_const_block",
                "struct Host;\nimpl Host { const _: () = { #[verin::closed_set] enum E { A } }; }\n",
            ),
            (
                "let_block_expr",
                "fn f() { let _ = { #[verin::domain(1..=7)] struct Local(u8); }; }\n",
            ),
        ] {
            assert_eq!(
                super::source_uses_verin_macros(src),
                Ok(true),
                "expected `{label}` initializer to be detected"
            );
        }
        assert_eq!(
            super::source_uses_verin_macros(
                "const _: () = { const S: &str = \"#[verin::domain(1..=7)]\"; };\n"
            ),
            Ok(false)
        );
    }

    #[test]
    fn verin_verus_ratchet_inspects_macro_rules_and_macro_invocation_bodies() {
        for (label, src) in [
            (
                "macro_rules_domain",
                "macro_rules! mk { ($n:ident) => { #[verin::domain(1..=7)] pub struct $n(u8); }; }\n",
            ),
            (
                "macro_rules_outer_alias",
                "use verin::domain as bounded;\nmacro_rules! mk { ($n:ident) => { #[bounded(1..=7)] pub struct $n(u8); }; }\n",
            ),
            (
                "macro_rules_inner_alias",
                "macro_rules! mk { ($n:ident) => { use verin::model as m; #[m] pub struct $n { x: u8 } }; }\n",
            ),
            (
                "macro_invocation_items",
                "cfg_if! { if #[cfg(all())] { #[verin::closed_set] pub enum E { A } } }\n",
            ),
            (
                "stmt_macro_invocation",
                "fn f() { define_type! { #[verin::domain(1..=7)] struct Local(u8); } }\n",
            ),
        ] {
            assert_eq!(
                super::source_uses_verin_macros(src),
                Ok(true),
                "expected `{label}` macro body to be detected"
            );
        }

        for (label, inert) in [
            ("stringify_macro", "const S: &str = stringify!(#[verin::domain(1..=7)]);\n"),
            ("println_literal", "fn f() { println!(\"#[verin::domain(1..=7)]\"); }\n"),
        ] {
            assert_eq!(
                super::source_uses_verin_macros(inert),
                Ok(false),
                "expected `{label}` to remain inert"
            );
        }
    }

    #[test]
    fn temp_dir_preserves_preexisting_marker_on_collision_and_early_error() -> Result<(), String> {
        let sandbox = TempDir::new("collision-sandbox")?;
        let pid = std::process::id();
        let colliding = sandbox.path.join(format!("symbiote-xtask-audit-{pid}-0"));
        let marker = colliding.join("owner");
        fs::create_dir(&colliding).map_err(|err| err.to_string())?;
        fs::write(&marker, b"previous owner").map_err(|err| err.to_string())?;

        // 1. Early-error startup (exhausted retry budget): Drop is never armed.
        assert!(TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 1).is_err());
        assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

        // 2. Normal completion: retries past colliding candidate, cleans only owned dir.
        let owned = TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4)?;
        let owned_path = owned.path.clone();
        assert_ne!(owned_path, colliding);
        owned.write("crates/demo/src/lib.rs", "pub fn ok() {}\n")?;
        assert_eq!(check_no_personal_paths(&owned.path), Ok(()));
        drop(owned);
        assert!(!owned_path.exists());
        assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

        // 3. Early-error exit after exclusive creation (check fails): owned dir cleaned up,
        //    colliding pre-existing marker preserved.
        let owned_err = TempDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4)?;
        let err_path = owned_err.path.clone();
        owned_err.write(
            "crates/demo/src/lib.rs",
            concat!("const P: &str = \"", "/", "Users", "/alice/dev\";\n"),
        )?;
        assert!(check_no_personal_paths(&owned_err.path).is_err());
        drop(owned_err);
        assert!(!err_path.exists());
        assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
        Ok(())
    }

    #[test]
    fn generic_json_schema_id_ratchet_enforces_schema_id_on_generic_impls() -> Result<(), String> {
        let valid = r#"
            impl<A, G> schemars::JsonSchema for Pattern<A, G> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Pattern") }
                fn schema_id() -> Cow<'static, str> { RawPattern::<A, G>::schema_id() }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { RawPattern::<A, G>::json_schema(g) }
            }
            impl schemars::JsonSchema for NonGeneric {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("NonGeneric") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
            impl<'a> schemars::JsonSchema for BorrowedOnly<'a> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("BorrowedOnly") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
            // impl<T> JsonSchema for CommentedOut<T> { fn schema_name() {} }
            const EXAMPLE: &str = "impl<T> JsonSchema for StringLiteral<T> {}";
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(valid), Ok(None));

        let missing = r#"
            impl<A, G> schemars::JsonSchema for Bad<A, G> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Bad") }
                // fn schema_id() -> Cow<'static, str> { ... }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(missing), Ok(Some(2)));

        let imported = r#"
            impl<T: JsonSchema> JsonSchema for ImportedBad<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("ImportedBad") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(imported), Ok(Some(2)));

        // Aliased `use schemars::JsonSchema as SchemaTrait`.
        let aliased_bad = r#"
            use schemars::JsonSchema as SchemaTrait;
            impl<T> SchemaTrait for AliasedBad<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("AliasedBad") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(aliased_bad),
            Ok(Some(3))
        );
        let aliased_ok = r#"
            use schemars::JsonSchema as SchemaTrait;
            impl<T> SchemaTrait for AliasedOk<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("AliasedOk") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("AliasedOk") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(aliased_ok), Ok(None));

        let dir = TempDir::new("generic-schema-id")?;
        dir.write("crates/demo/src/lib.rs", valid)?;
        assert_eq!(super::check_generic_json_schema_id(&dir.path), Ok(()));

        dir.write("crates/demo/src/lib.rs", missing)?;
        assert!(super::check_generic_json_schema_id(&dir.path).is_err());
        Ok(())
    }

    #[test]
    fn generic_json_schema_id_ratchet_handles_syn_ast_and_cfg_edge_cases() {
        // Array types with `;` and bit-shift `<<` inside `[]`, plus const-generic braces.
        let array_shift_bad = r#"
            impl<T> schemars::JsonSchema for Wrapper<[T; 1 << 1]> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(array_shift_bad),
            Ok(Some(2))
        );
        let array_shift_ok = r#"
            impl<T> schemars::JsonSchema for Wrapper<[T; 1 << 1]> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(array_shift_ok),
            Ok(None)
        );

        let const_brace_bad = r#"
            impl<T> schemars::JsonSchema for Wrapper<T, { 1 + 1 }> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(const_brace_bad),
            Ok(Some(2))
        );
        let const_brace_ok = r#"
            impl<T> schemars::JsonSchema for Wrapper<T, { 1 + 1 }> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(const_brace_ok),
            Ok(None)
        );

        let reexport_bad = r#"
            impl<T> api::JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(reexport_bad),
            Ok(Some(2))
        );

        let raw_ident_bad = r#"
            impl<T> schemars::r#JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(raw_ident_bad),
            Ok(Some(2))
        );

        let cfg_gated_schema_id = r#"
            impl<T> schemars::JsonSchema for Wrapper<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                #[cfg(feature = "serde")]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(cfg_gated_schema_id),
            Ok(Some(2))
        );

        let cfg_any_schema_id = r#"
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[core::cfg(any())]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(cfg_any_schema_id),
            Ok(Some(2))
        );

        let scoped_alias_non_leak = "
            pub mod sub {
                pub use schemars::JsonSchema as LocalTrait;
            }
            impl<T> LocalTrait for Unrelated<T> {}
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(scoped_alias_non_leak),
            Ok(None)
        );
    }

    #[test]
    fn generic_json_schema_id_ratchet_enforces_const_generic_impls() {
        let const_generic_bad = "
            impl<const N: usize> schemars::JsonSchema for Buffer<N> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Buffer\") }
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(const_generic_bad),
            Ok(Some(2))
        );
        let const_generic_ok = "
            impl<const N: usize> schemars::JsonSchema for Buffer<N> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Buffer\") }
                fn schema_id() -> Cow<'static, str> { Cow::Owned(format!(\"Buffer<{N}>\")) }
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(const_generic_ok),
            Ok(None)
        );
    }

    #[test]
    fn generic_json_schema_id_ratchet_rejects_cfg_attr_gated_schema_id() {
        let cfg_attr_bad = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[cfg_attr(all(), cfg(any()))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(cfg_attr_bad),
            Ok(Some(2))
        );

        let nested_cfg_attr_bad = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[core::cfg_attr(all(), std::cfg_attr(all(), core::cfg(feature = \"x\")))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(nested_cfg_attr_bad),
            Ok(Some(2))
        );

        let harmless_cfg_attr_ok = "
            impl<T> schemars::JsonSchema for Wrapper<T> {
                #[cfg_attr(test, allow(dead_code))]
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Wrapper\") }
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(harmless_cfg_attr_ok),
            Ok(None)
        );
    }

    #[test]
    fn generic_json_schema_id_ratchet_resolves_local_submodule_reexports() {
        let imported_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            use exports::LocalTrait;
            impl<T> LocalTrait for Bad<T> {}
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(imported_reexport),
            Ok(Some(4))
        );

        let qualified_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            impl<T> exports::LocalTrait for Bad<T> {}
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(qualified_reexport),
            Ok(Some(3))
        );

        let glob_reexport = "
            mod exports { pub use schemars::JsonSchema as LocalTrait; }
            use exports::*;
            impl<T> LocalTrait for Bad<T> {}
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(glob_reexport),
            Ok(Some(4))
        );

        let reverse_order_reexport = "
            mod exports { pub use super::defs::JS; }
            mod defs { pub use schemars::JsonSchema as JS; }
            use exports::JS;
            impl<T> JS for Bad<T> {}
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(reverse_order_reexport),
            Ok(Some(5))
        );

        let multi_hop_reverse_reexport = "
            mod a { pub use super::b::JS; }
            mod b { pub use super::c::JS; }
            mod c { pub use schemars::JsonSchema as JS; }
            impl<T> a::JS for Bad<T> {}
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(multi_hop_reverse_reexport),
            Ok(Some(5))
        );

        let reverse_order_verin = "
            mod exports { pub use super::defs::bounded; }
            mod defs { pub use verin::domain as bounded; }
            use exports::bounded;
            #[bounded(1..=7)]
            pub struct Count(u8);
        ";
        assert_eq!(super::source_uses_verin_macros(reverse_order_verin), Ok(true));

        // Cyclic module re-exports terminate cleanly within the bounded fixpoint.
        let cyclic = "
            mod a { pub use super::b as b_alias; }
            mod b { pub use super::a as a_alias; }
            pub struct Plain;
        ";
        assert_eq!(super::source_uses_verin_macros(cyclic), Ok(false));
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cyclic), Ok(None));
    }

    #[test]
    fn scope_resolution_supports_crate_paths_and_module_aliases() {
        let crate_path_grouped = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            mod consumer {
                use crate::exports::{bounded, JS};
                #[bounded(1..=7)]
                pub struct Count(u8);
                impl<T> JS for Bad<T> {}
            }
        ";
        assert_eq!(super::source_uses_verin_macros(crate_path_grouped), Ok(true));
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(crate_path_grouped),
            Ok(Some(10))
        );

        let crate_path_direct = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            mod consumer {
                #[crate::exports::bounded(1..=7)]
                pub struct Count(u8);
                impl<T> crate::exports::JS for Bad<T> {}
            }
        ";
        assert_eq!(super::source_uses_verin_macros(crate_path_direct), Ok(true));
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(crate_path_direct),
            Ok(Some(9))
        );

        let module_alias_qualified = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            use exports as e;
            #[e::bounded(1..=7)]
            pub struct Count(u8);
            impl<T> e::JS for Bad<T> {}
        ";
        assert_eq!(super::source_uses_verin_macros(module_alias_qualified), Ok(true));
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(module_alias_qualified),
            Ok(Some(9))
        );

        let module_alias_reimport = "
            mod exports {
                pub use verin::domain as bounded;
                pub use schemars::JsonSchema as JS;
            }
            use exports as e;
            use e::{bounded, JS};
            #[bounded(1..=7)]
            pub struct Count(u8);
            impl<T> JS for Bad<T> {}
        ";
        assert_eq!(super::source_uses_verin_macros(module_alias_reimport), Ok(true));
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(module_alias_reimport),
            Ok(Some(10))
        );
    }

    #[test]
    fn generic_json_schema_id_ratchet_walks_const_and_static_initializers() {
        let const_anon_bad = "
            const _: () = {
                impl<T> schemars::JsonSchema for Hidden<T> {
                    fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"Hidden\") }
                }
            };
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(const_anon_bad),
            Ok(Some(3))
        );

        let static_bad = "
            static INIT: () = {
                use schemars::JsonSchema as JS;
                impl<const N: usize> JS for StaticBuf<N> {}
            };
        ";
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(static_bad), Ok(Some(4)));

        let impl_const_bad = "
            struct Host;
            impl Host {
                const _: () = {
                    impl<T> schemars::JsonSchema for Nested<T> {}
                };
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(impl_const_bad),
            Ok(Some(5))
        );

        let const_anon_ok = "
            const _: () = {
                impl<T> schemars::JsonSchema for Hidden<T> {
                    fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"Hidden\") }
                }
            };
        ";
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_anon_ok), Ok(None));
    }

    #[test]
    fn generic_json_schema_id_ratchet_inspects_macro_rules_and_macro_bodies() {
        let macro_rules_bad = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> schemars::JsonSchema for $ty<T> {
                        fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(macro_rules_bad),
            Ok(Some(4))
        );

        let macro_rules_const_bad = "
            macro_rules! impl_buf_schema {
                ($ty:ident) => {
                    impl<const N: usize> schemars::JsonSchema for $ty<N> {
                        #[cfg_attr(all(), cfg(any()))]
                        fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(macro_rules_const_bad),
            Ok(Some(4))
        );

        let cfg_if_bad = "
            cfg_if! {
                if #[cfg(feature = \"schemars\")] {
                    impl<T> schemars::JsonSchema for Gated<T> {}
                }
            }
        ";
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cfg_if_bad), Ok(Some(4)));

        let macro_rules_ok = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> schemars::JsonSchema for $ty<T> {
                        fn schema_id() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                    impl<'a> schemars::JsonSchema for $ty<'a> {}
                };
            }
            const INERT: &str = stringify!(impl<T> schemars::JsonSchema for Ignored<T> {});
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(macro_rules_ok),
            Ok(None)
        );

        let dollar_crate_schema_bad = "
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> $crate::schemars::JsonSchema for $ty<T> {
                        fn schema_name() -> Cow<'static, str> { Cow::Borrowed(\"X\") }
                    }
                };
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_schema_bad),
            Ok(Some(4))
        );

        let dollar_crate_alias_bad = "
            pub mod exports { pub use schemars::JsonSchema as JS; }
            macro_rules! impl_schema {
                ($ty:ident) => {
                    impl<T> $crate::exports::JS for $ty<T> {}
                };
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_alias_bad),
            Ok(Some(5))
        );

        let dollar_crate_verin = "
            macro_rules! mk {
                ($n:ident) => {
                    #[$crate::verin::domain(1..=7)]
                    pub struct $n(u8);
                };
            }
        ";
        assert_eq!(super::source_uses_verin_macros(dollar_crate_verin), Ok(true));

        let dollar_crate_verin_alias = "
            pub mod exports { pub use verin::domain as bounded; }
            macro_rules! mk {
                ($n:ident) => {
                    #[cfg_attr(all(), $crate::exports::bounded(1..=7))]
                    pub struct $n(u8);
                };
            }
        ";
        assert_eq!(super::source_uses_verin_macros(dollar_crate_verin_alias), Ok(true));
    }

    #[test]
    fn macro_transcriber_use_statements_normalize_dollar_crate() {
        let dollar_crate_use_schema = "
            pub mod defs { pub use schemars::JsonSchema as JS; }
            macro_rules! impl_schema {
                ($ty:ident) => {
                    use $crate::defs as d;
                    impl<T> d::JS for $ty<T> {}
                };
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(dollar_crate_use_schema),
            Ok(Some(6))
        );

        let dollar_crate_use_verin = "
            pub mod defs { pub use verin::domain as bounded; }
            macro_rules! mk {
                ($n:ident) => {
                    use $crate::defs as d;
                    #[d::bounded(1..=7)]
                    pub struct $n(u8);
                };
            }
        ";
        assert_eq!(super::source_uses_verin_macros(dollar_crate_use_verin), Ok(true));
    }

    #[test]
    fn verin_scope_graph_handles_cyclic_module_aliases_and_deep_reverse_chains() {
        let cyclic_fanout = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
                pub use verin::domain as bounded;
            }
            #[a::x::y::z::bounded(1..=7)]
            pub struct Count(u8);
        ";
        assert_eq!(super::source_uses_verin_macros(cyclic_fanout), Ok(true));

        let cyclic_clean = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
            }
            pub struct Plain;
        ";
        assert_eq!(super::source_uses_verin_macros(cyclic_clean), Ok(false));

        let mut deep_chain = String::new();
        for idx in 0..40 {
            let next = idx + 1;
            let _ = std::fmt::Write::write_fmt(
                &mut deep_chain,
                format_args!("mod m{idx} {{ pub use super::m{next}::bounded; }}\n"),
            );
        }
        deep_chain.push_str("mod m40 { pub use verin::domain as bounded; }\n");
        deep_chain.push_str("#[m0::bounded(1..=7)]\npub struct DeepCount(u8);\n");
        assert_eq!(super::source_uses_verin_macros(&deep_chain), Ok(true));
    }

    #[test]
    fn json_schema_scope_graph_handles_cyclic_module_aliases_and_deep_reverse_chains() {
        let cyclic_fanout = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
                pub use schemars::JsonSchema as JS;
            }
            impl<T> a::x::y::z::JS for Wrap<T> {}
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(cyclic_fanout),
            Ok(Some(8))
        );

        let cyclic_clean = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
            }
            pub struct Plain;
        ";
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(cyclic_clean), Ok(None));

        let mut deep_chain = String::new();
        for idx in 0..40 {
            let next = idx + 1;
            let _ = std::fmt::Write::write_fmt(
                &mut deep_chain,
                format_args!("mod m{idx} {{ pub use super::m{next}::JS; }}\n"),
            );
        }
        deep_chain.push_str("mod m40 { pub use schemars::JsonSchema as JS; }\n");
        deep_chain.push_str("impl<T> m0::JS for Wrap<T> {}\n");
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(&deep_chain),
            Ok(Some(42))
        );
    }

    #[test]
    fn json_schema_scope_resolves_out_of_line_crate_path_aliases() -> Result<(), String> {
        let single_file = "
            mod defs;
            use crate::defs::JsonSchema as JS;
            impl<T> JS for Wrap<T> {}
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(single_file),
            Ok(Some(4))
        );

        let dir = TempDir::new("json-schema-out-of-line-mod")?;
        dir.write("crates/demo/src/defs.rs", "pub use schemars::JsonSchema as JS;\n")?;
        dir.write(
            "crates/demo/src/consumer.rs",
            "use crate::defs::JS;\nimpl<T> JS for Wrap<T> {}\n",
        )?;
        dir.write("crates/demo/src/lib.rs", "mod defs;\nmod consumer;\n")?;
        let err = super::check_generic_json_schema_id(&dir.path);
        assert!(
            err.as_ref().is_err_and(|msg| msg.contains("consumer.rs:2")),
            "expected out-of-line crate::defs::JS missing schema_id in consumer.rs:2, got: {err:?}"
        );
        Ok(())
    }

    #[test]
    fn verin_scope_resolves_out_of_line_crate_path_aliases() -> Result<(), String> {
        let single_file = "
            mod defs;
            use crate::defs::verin::domain as bounded;
            #[bounded(1..=7)]
            pub struct Count(u8);
        ";
        assert_eq!(super::source_uses_verin_macros(single_file), Ok(true));

        let single_file_non_verin = "
            mod domain;
            use crate::domain::Count;
            #[derive(Debug)]
            pub struct Plain(Count);
        ";
        assert_eq!(super::source_uses_verin_macros(single_file_non_verin), Ok(false));

        let dir = TempDir::new("verin-out-of-line-mod")?;
        dir.write(
            "crates/symbiote-out/Cargo.toml",
            "[package]\nname = \"symbiote-out\"\nversion = \"0.0.0\"\n",
        )?;
        dir.write("crates/symbiote-out/src/defs.rs", "pub use verin::domain as bounded;\n")?;
        dir.write(
            "crates/symbiote-out/src/consumer.rs",
            "use crate::defs::bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
        )?;
        dir.write("crates/symbiote-out/src/lib.rs", "mod defs;\nmod consumer;\n")?;
        let err = check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]);
        assert!(
            err.as_ref().is_err_and(|msg| msg.contains("crates/symbiote-out")),
            "expected out-of-line crate::defs::bounded to require verus metadata, got: {err:?}"
        );
        Ok(())
    }

    #[test]
    fn macro_rules_scanners_ignore_matchers_and_inspect_expansion_bodies_only() {
        let matcher_only_verin = "
            macro_rules! strip_verin {
                (#[verin::domain(1..=7)] $name:ident) => {
                    pub struct $name(u8);
                };
            }
            strip_verin!(#[verin::domain(1..=7)] Count);
            cfg_if! {
                if #[cfg(all())] {
                    macro_rules! nested_strip {
                        [#[verin::model] $name:ident] => (pub struct $name;);
                    }
                    nested_strip!(#[verin::model] Nested);
                }
            }
        ";
        assert_eq!(super::source_uses_verin_macros(matcher_only_verin), Ok(false));

        let forwarding_verin = "
            macro_rules! passthrough {
                ($($tt:tt)*) => { $($tt)* };
            }
            passthrough!(#[verin::domain(1..=7)] pub struct Count(u8););
        ";
        assert_eq!(super::source_uses_verin_macros(forwarding_verin), Ok(true));

        let matcher_only_schema = "
            macro_rules! describe_impl {
                (impl<T> schemars::JsonSchema for $ty:ident<T> {}) => {
                    \"matched\"
                };
            }
            describe_impl!(impl<T> schemars::JsonSchema for Wrap<T> {});
            cfg_if! {
                if #[cfg(all())] {
                    macro_rules! nested_describe {
                        (impl<T> schemars::JsonSchema for $ty:ident<T> {}) => { \"ok\" };
                    }
                    nested_describe!(impl<T> schemars::JsonSchema for Wrap<T> {});
                }
            }
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(matcher_only_schema),
            Ok(None)
        );

        let forwarding_schema = "
            macro_rules! passthrough {
                ($($tt:tt)*) => { $($tt)* };
            }
            passthrough!(impl<T> schemars::JsonSchema for Wrap<T> {});
        ";
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(forwarding_schema),
            Ok(Some(5))
        );

        let second_arm_body_still_caught = "
            macro_rules! multi_arm {
                (#[verin::domain(1..=7)] $name:ident) => { pub struct $name(u8); };
                ($name:ident) => { #[verin::domain(1..=7)] pub struct $name(u8); };
            }
        ";
        assert_eq!(super::source_uses_verin_macros(second_arm_body_still_caught), Ok(true));
    }

    #[test]
    fn workflow_pinning_ratchet_enforces_full_sha_pins_version_comments_and_zero_latest_runners()
    -> Result<(), String> {
        let valid = "\
name: CI
jobs:
  ci:
    # comment mentioning ubuntu-latest is ignored
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - uses: dtolnay/rust-toolchain@d915a31d3cb64096b97269d1c7dd6373c82e7d31 # v1
      - uses: actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0-rc.1+build.4
      - { name: Flow pin, uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 } # v7.0.1
      - uses: ./.github/actions/local-helper
      - name: Script block
        run: |
          echo \"uses: actions/checkout@v4\"
          echo \"ubuntu-latest\"
";
        assert_eq!(super::find_workflow_pinning_violation(valid), None);

        for (label, bad_yaml, expected) in [
            (
                "floating major tag",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@v4\n",
                "40-character commit SHA",
            ),
            (
                "floating branch",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@main # main\n",
                "40-character commit SHA",
            ),
            (
                "short sha",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5 # v7.0.1\n",
                "40-character commit SHA",
            ),
            (
                "missing version comment",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n",
                "version",
            ),
            (
                "non-version TODO comment",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # TODO\n",
                "version",
            ),
            (
                "multi-space dash uses",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      -   uses: actions/checkout@v4\n",
                "40-character commit SHA",
            ),
            (
                "inline flow mapping uses",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - { uses: actions/checkout@main }\n",
                "40-character commit SHA",
            ),
            (
                "folded scalar uses",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: >-\n          actions/checkout@v4\n",
                "40-character commit SHA",
            ),
            ("ubuntu-latest runner", "jobs:\n  ci:\n    runs-on: ubuntu-latest\n", "latest"),
            (
                "matrix macos-latest runner",
                "jobs:\n  ci:\n    strategy:\n      matrix:\n        os: [ubuntu-24.04, macos-latest]\n    runs-on: ${{ matrix.os }}\n",
                "latest",
            ),
            (
                "folded runs-on ubuntu-latest",
                "jobs:\n  ci:\n    runs-on: >-\n      ubuntu-latest\n",
                "latest",
            ),
            (
                "container rust:latest",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: rust:latest\n",
                "latest",
            ),
            (
                "container image latest",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container:\n      image: ghcr.io/org/tool:latest\n",
                "latest",
            ),
            (
                "flow container image latest",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: { image: rust:latest }\n",
                "latest",
            ),
        ] {
            let violation = super::find_workflow_pinning_violation(bad_yaml);
            assert!(
                violation.as_ref().is_some_and(|msg| msg.contains(expected)),
                "case `{label}` expected violation containing `{expected}`, got: {violation:?}"
            );
        }

        let dir = TempDir::new("workflow-pinning")?;
        assert!(super::check_github_workflows_pinned(&dir.path).is_err());

        dir.write(".github/workflows/ci.yml", valid)?;
        assert_eq!(super::check_github_workflows_pinned(&dir.path), Ok(()));

        dir.write(".github/workflows/bad.yaml", "jobs:\n  ci:\n    runs-on: windows-latest\n")?;
        assert!(super::check_github_workflows_pinned(&dir.path).is_err());
        Ok(())
    }

    #[test]
    fn workflow_pinning_ratchet_tightens_version_comment_validation() {
        for ok_comment in ["v0.1.0", "v1", "v1.2", "v1.2.3-0a", "v1.2.3-rc.0+001"] {
            let yaml = format!(
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # {ok_comment}\n"
            );
            assert_eq!(
                super::find_workflow_pinning_violation(&yaml),
                None,
                "expected valid version comment `{ok_comment}` to pass"
            );
        }

        for bad_comment in [
            "v1.2.3.4",
            "v1.2.3-..",
            "v1.2.3-rc.",
            "v1.2.3+a+b",
            "v1.2.3---",
            "v1.2.3-",
            "v01.2.3",
            "v1.02.3",
            "v1.2.03",
            "v00",
            "v1.2.3-rc.01",
            "v1.2.3-01",
            "v1-rc.1",
        ] {
            let yaml = format!(
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # {bad_comment}\n"
            );
            let violation = super::find_workflow_pinning_violation(&yaml);
            assert!(
                violation.as_ref().is_some_and(|msg| msg.contains("version")),
                "expected version comment rejection for `{bad_comment}`, got: {violation:?}"
            );
        }
    }

    #[test]
    fn workflow_pinning_ratchet_inspects_yaml_flow_sequences() {
        let valid_flow_seq = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps: [{ name: Checkout, uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 }] # v7.0.1
";
        assert_eq!(super::find_workflow_pinning_violation(valid_flow_seq), None);

        for (label, bad_yaml) in [
            (
                "single-line flow sequence",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [{ uses: actions/checkout@v4 }]\n",
            ),
            (
                "multi-item flow sequence",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [{ uses: ./.github/actions/local }, { uses: actions/checkout@v4 }]\n",
            ),
            (
                "multi-line flow sequence with trailing comma",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [\n      { uses: actions/checkout@v4 },\n    ]\n",
            ),
        ] {
            let violation = super::find_workflow_pinning_violation(bad_yaml);
            assert!(
                violation.as_ref().is_some_and(|msg| msg.contains("40-character commit SHA")),
                "case `{label}` expected SHA pin failure, got: {violation:?}"
            );
        }
    }

    #[test]
    fn workflow_pinning_ratchet_exits_folded_scalar_before_sibling_uses() {
        let folded_name_before_bad_uses = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - name: >-
          Checkout workspace
        uses: actions/checkout@v4
";
        let violation = super::find_workflow_pinning_violation(folded_name_before_bad_uses);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains("40-character commit SHA")),
            "expected sibling uses after `- name: >-` to be checked, got: {violation:?}"
        );

        let multi_space_dash_folded = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      -   name: >-
            Checkout workspace
          uses: actions/checkout@v4
";
        let violation = super::find_workflow_pinning_violation(multi_space_dash_folded);
        assert!(
            violation.as_ref().is_some_and(|msg| msg.contains("40-character commit SHA")),
            "expected sibling uses after `-   name: >-` to be checked, got: {violation:?}"
        );

        let folded_name_before_valid_uses = "\
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - name: >-
          Checkout workspace
        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
";
        assert_eq!(super::find_workflow_pinning_violation(folded_name_before_valid_uses), None);
    }

    #[test]
    fn workflow_pinning_ratchet_decodes_yaml_escapes_and_allows_latest_in_name_fields() {
        let allowed_name_mentions = "\
name: Guard against rust:latest and ubuntu-latest
jobs:
  ci:
    name: Reject rust:latest images
    runs-on: ubuntu-24.04
    steps:
      - name: Verify rust:latest is rejected
        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
      - name: >-
          Check rust:latest and ubuntu-latest rejection
        run: echo \"rust:latest\"
      - { name: \"Flow name mentioning rust:latest\", uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 } # v7.0.1
";
        assert_eq!(super::find_workflow_pinning_violation(allowed_name_mentions), None);

        for (label, bad_yaml, expected) in [
            (
                "hex-escaped container latest",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: \"rust:\\x6catest\"\n",
                "latest",
            ),
            (
                "unicode-escaped runs-on latest",
                "jobs:\n  ci:\n    runs-on: \"ubuntu-\\u006catest\"\n",
                "latest",
            ),
            (
                "hex-escaped flow container image",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: { image: \"rust:\\x6catest\" }\n",
                "latest",
            ),
            (
                "hex-escaped matrix runner list",
                "jobs:\n  ci:\n    strategy:\n      matrix:\n        os: [ubuntu-24.04, \"macos-\\x6catest\"]\n    runs-on: ${{ matrix.os }}\n",
                "latest",
            ),
            (
                "hex-escaped uses key and value",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - \"\\x75ses\": \"actions/checkout\\x40v4\"\n",
                "40-character commit SHA",
            ),
        ] {
            let violation = super::find_workflow_pinning_violation(bad_yaml);
            assert!(
                violation.as_ref().is_some_and(|msg| msg.contains(expected)),
                "case `{label}` expected violation containing `{expected}`, got: {violation:?}"
            );
        }
    }

    #[test]
    fn extract_scenario_tags_matches_valid_bounded_tags_only() {
        assert_eq!(
            extract_scenario_tags("  @PETRI-01 @CTX-002 // `@APP-08`"),
            vec!["@PETRI-01", "@CTX-002", "@APP-08"]
        );
        assert_eq!(
            extract_scenario_tags("email user@EXAMPLE-01 or @lower-01 or @BAD-"),
            Vec::<String>::new()
        );
        assert_eq!(extract_scenario_tags("@PETRI-01-EXTRA or @PETRI-01A"), Vec::<String>::new());
    }

    #[test]
    fn gherkin_scenario_tag_parity_enforces_strict_bidirectional_binding() -> Result<(), String> {
        let dir = TempDir::new("gherkin-tag-parity")?;
        dir.write(
            "spec/features/demo.feature",
            "Feature: Demo\n  @DEMO-01\n  Scenario: First\n    Given @DEMO-01 context\n",
        )?;
        dir.write(
            "crates/symbiote-demo/tests/demo_scenarios.rs",
            "/// Scenario `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
        )?;
        assert_eq!(check_gherkin_scenario_tag_parity(&dir.path), Ok(()));

        // Unbound declared tag fails strictly with no allowlist escape hatch.
        dir.write(
            "spec/features/demo.feature",
            "Feature: Demo\n  @DEMO-01\n  Scenario: First\n  @DEMO-02\n  Scenario: Second\n",
        )?;
        assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        // Binding the tag in tests restores strict parity.
        dir.write(
            "crates/symbiote-demo/tests/demo_scenarios.rs",
            "/// Scenarios `@DEMO-01` and `@DEMO-02`.\n#[test]\nfn demo() {}\n",
        )?;
        assert_eq!(check_gherkin_scenario_tag_parity(&dir.path), Ok(()));

        // Orphaned test tag missing from `spec/features/` must fail.
        dir.write(
            "crates/symbiote-demo/tests/demo_scenarios.rs",
            "/// Scenarios `@DEMO-01`, `@DEMO-02`, and `@DEMO-99`.\n",
        )?;
        assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        // Duplicate tag declaration across feature files must fail.
        dir.write(
            "crates/symbiote-demo/tests/demo_scenarios.rs",
            "/// Scenarios `@DEMO-01` and `@DEMO-02`.\n#[test]\nfn demo() {}\n",
        )?;
        dir.write("spec/features/dup.feature", "Feature: Dup\n  @DEMO-01\n  Scenario: Copy\n")?;
        assert!(check_gherkin_scenario_tag_parity(&dir.path).is_err());

        Ok(())
    }

    #[test]
    fn gherkin_scenario_tag_parity_requires_executable_test_binding() -> Result<(), String> {
        let dir = TempDir::new("gherkin-exec-binding")?;
        dir.write(
            "spec/features/demo.feature",
            "Feature: Demo\n  @DEMO-01\n  Scenario: Executable binding required\n",
        )?;

        // Negative fixtures: comments or non-test helpers must NOT satisfy binding.
        for (label, source) in [
            (
                "file-header inner doc comment right above test",
                "//! Covers `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
            ),
            (
                "blank-line-separated comment above test",
                "// Covers `@DEMO-01`.\n\n#[test]\nfn demo_01() {}\n",
            ),
            (
                "doc comment on non-test helper function",
                "/// Bound to `@DEMO-01`.\nfn helper() {}\n#[test]\nfn demo_01() { helper(); }\n",
            ),
            ("empty proptest macro without test fn", "proptest! {\n    // `@DEMO-01`\n}\n"),
        ] {
            dir.write("crates/symbiote-demo/tests/demo_scenarios.rs", source)?;
            let err = check_gherkin_scenario_tag_parity(&dir.path);
            assert!(
                err.as_ref().is_err_and(|m| m.contains("outside executable")),
                "expected non-executable binding rejection for {label}, got: {err:?}"
            );
        }

        // Positive fixtures: doc/line comment directly on #[test], inside #[test] body,
        // and on/inside executable proptest! invocations all satisfy binding.
        for (label, source) in [
            (
                "doc comment directly above #[test]",
                "/// Bound to `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
            ),
            (
                "line comment directly above #[test]",
                "// Bound to `@DEMO-01`.\n#[test]\nfn demo_01() {}\n",
            ),
            (
                "tag inside #[test] body",
                "#[test]\nfn demo_01() {\n    // Verifies `@DEMO-01`.\n    assert!(true);\n}\n",
            ),
            (
                "tag above executable proptest! block",
                "/// Bound to `@DEMO-01`.\nproptest! {\n    #[test]\n    fn prop_demo_01(x in 0u8..10) { assert!(x < 10); }\n}\n",
            ),
            (
                "tag inside executable proptest! block",
                "proptest! {\n    /// Bound to `@DEMO-01`.\n    #[test]\n    fn prop_demo_01(x in 0u8..10) { assert!(x < 10); }\n}\n",
            ),
        ] {
            dir.write("crates/symbiote-demo/tests/demo_scenarios.rs", source)?;
            assert_eq!(
                check_gherkin_scenario_tag_parity(&dir.path),
                Ok(()),
                "expected executable binding to pass for {label}"
            );
        }

        Ok(())
    }

    #[test]
    fn workflow_pinning_ratchet_handles_structural_yaml_and_scopes_name_exemption() {
        let valid_composite = "\
name: Guard against ubuntu-latest
runs:
  using: composite
  steps:
    - name: Verify ubuntu-latest is blocked
      run: echo rust:latest
    - uses: >- # v7.0.1
        actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
";
        assert_eq!(super::find_workflow_pinning_violation(valid_composite), None);

        for (label, bad_yaml, expected) in [
            (
                "flow-sequence single-entry mapping uses",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [uses: actions/checkout@v4]\n",
                "40-character commit SHA",
            ),
            (
                "multiline flow sequence sharing opening bracket line",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [{ uses: actions/checkout@v4 },\n    ]\n",
                "40-character commit SHA",
            ),
            (
                "multiline flow-sequence single-entry mapping",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps: [uses: actions/checkout@v4,\n      { uses: ./.github/actions/local }]\n",
                "40-character commit SHA",
            ),
            (
                "double-quoted line continuation container latest",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    container: \"rust:la\\\n      test\"\n",
                "latest",
            ),
            (
                "double-quoted line continuation uses",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: \"actions/checkout@\\\n          v4\"\n",
                "40-character commit SHA",
            ),
            (
                "strategy matrix name list with ubuntu-latest",
                "jobs:\n  ci:\n    strategy:\n      matrix:\n        name: [ubuntu-latest]\n    runs-on: ${{ matrix.name }}\n",
                "latest",
            ),
            (
                "strategy matrix include name with ubuntu-latest",
                "jobs:\n  ci:\n    strategy:\n      matrix:\n        include:\n          - name: ubuntu-latest\n    runs-on: ${{ matrix.name }}\n",
                "latest",
            ),
            (
                "env name field with rust:latest",
                "jobs:\n  ci:\n    runs-on: ubuntu-24.04\n    env:\n      name: rust:latest\n",
                "latest",
            ),
            (
                "top-level name sequence with ubuntu-latest",
                "name: [ubuntu-latest]\njobs:\n  ci:\n    runs-on: ubuntu-24.04\n",
                "latest",
            ),
            (
                "yaml alias from exempt display name to runs-on",
                "jobs:\n  ci:\n    name: &runner ubuntu-latest\n    runs-on: *runner\n",
                "latest",
            ),
            (
                "yaml alias from exempt display name to uses",
                "jobs:\n  ci:\n    name: &act actions/checkout@v4\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: *act\n",
                "40-character commit SHA",
            ),
            (
                "yaml alias for uses key",
                "jobs:\n  ci:\n    name: &k uses\n    runs-on: ubuntu-24.04\n    steps:\n      - *k : actions/checkout@v4\n",
                "40-character commit SHA",
            ),
            ("malformed yaml fails closed", "jobs: [unclosed\n", "invalid workflow YAML"),
        ] {
            let violation = super::find_workflow_pinning_violation(bad_yaml);
            assert!(
                violation.as_ref().is_some_and(|msg| msg.contains(expected)),
                "case `{label}` expected violation containing `{expected}`, got: {violation:?}"
            );
        }
    }

    fn sample_verin_lockfile(rev: &str) -> String {
        let src = format!("git+https://github.com/dkubb/verin.git?rev={rev}#{rev}");
        format!(
            "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-core\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-macros\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\n[[package]]\nname = \"verin-macros-impl\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n"
        )
    }

    #[test]
    fn verin_pin_parity_enforces_root_xtask_members_and_docs() -> Result<(), String> {
        const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
        const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
        let root_ok = format!(
            "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\nexclude = [\"xtask\", \".tools\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
        );
        let xtask_ok = format!(
            "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
        );
        let crate_ok = "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, features = [\"serde\"] }\n";
        let docs_ok =
            format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n");

        let dir = TempDir::new("verin-pin-parity")?;
        dir.write("Cargo.toml", &root_ok)?;
        dir.write("xtask/Cargo.toml", &xtask_ok)?;
        dir.write("crates/symbiote-petri/Cargo.toml", crate_ok)?;
        dir.write(
            "apps/symbiote/Cargo.toml",
            "[package]\nname = \"symbiote\"\n[dependencies]\nverin = { workspace = true }\n",
        )?;
        dir.write("docs/verification.md", &docs_ok)?;
        dir.write("docs/verin-feature-requests.md", &docs_ok)?;
        dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
        dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
        assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

        // 7-char short SHA prefix alone in docs/verification.md must NOT pass.
        dir.write(
            "docs/verification.md",
            "# Verification\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
        )?;
        let short_doc_err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| "expected short SHA in docs/verification.md to fail".to_owned())?;
        assert!(
            short_doc_err.contains("exact pinned `verin` rev"),
            "unexpected error: {short_doc_err}"
        );

        // 40-char SHA sharing the 7-char prefix but differing at the end must NOT pass.
        dir.write(
            "docs/verification.md",
            &format!(
                "# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{OTHER_REV}`\n"
            ),
        )?;
        assert!(super::check_verin_pin_parity(&dir.path).is_err());

        // Legacy `.tools/verin-pin` in docs must fail even if URL and rev are present.
        dir.write(
            "docs/verification.md",
            &format!("# Verification\n\n- `.tools/verin-pin` `https://github.com/dkubb/verin.git` `{REV}`\n"),
        )?;
        assert!(super::check_verin_pin_parity(&dir.path).is_err());
        dir.write("docs/verification.md", &docs_ok)?;

        // Mismatched xtask rev or extra Verin family dependency in xtask must fail.
        for (bad_xtask, expected_err) in [
            (
                format!(
                    "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{OTHER_REV}\", default-features = false }}\n"
                ),
                "pins `verin` rev",
            ),
            (
                format!(
                    "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\nverin-core = {{ git = \"https://github.com/dkubb/verin\", branch = \"main\" }}\n"
                ),
                "duplicate `verin` dependency `verin-core`",
            ),
        ] {
            dir.write("xtask/Cargo.toml", &bad_xtask)?;
            let err = super::check_verin_pin_parity(&dir.path)
                .err()
                .ok_or_else(|| format!("expected failure for xtask manifest:\n{bad_xtask}"))?;
            assert!(
                err.contains(expected_err),
                "expected error containing `{expected_err}`, got: {err}"
            );
        }
        dir.write("xtask/Cargo.toml", &xtask_ok)?;

        // Duplicate inline pin or renamed package in a workspace crate must fail.
        for bad_member in [
            format!(
                "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { path = \"../../../symbiote-2026-dec/.tools/verin-pin\", default-features = false }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nv = { package = \"verin\", workspace = true }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, default-features = true }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nverin-core = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nverin-core = { path = \"../local-verin-core\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nvm = { package = \"verin-macros\", path = \"../local-verin-macros\" }\n".to_owned(),
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\nvmi = { package = \"verin-macros-impl\", git = \"https://github.com/dkubb/verin\" }\n".to_owned(),
        ] {
            dir.write("crates/symbiote-petri/Cargo.toml", &bad_member)?;
            assert!(
                super::check_verin_pin_parity(&dir.path).is_err(),
                "expected failure for member manifest:\n{bad_member}"
            );
        }
        dir.write("crates/symbiote-petri/Cargo.toml", crate_ok)?;

        // Legacy marker in root Cargo.toml or branch/default-features violations must fail
        // with their specific diagnostic rather than an incidental mismatch.
        for (bad_root, expected_err) in [
            (
                format!(
                    "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\nexclude = [\"xtask\", \".tools/verin-pin\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
                ),
                "forbidden legacy path marker",
            ),
            (
                format!(
                    "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", branch = \"main\", default-features = false }}\n"
                ),
                "must not set `branch`",
            ),
            (
                format!(
                    "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\" }}\n"
                ),
                "default-features = false",
            ),
            (
                format!(
                    "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\nverin-core = {{ git = \"https://github.com/dkubb/verin\", branch = \"main\" }}\n"
                ),
                "duplicate `verin` workspace dependency `verin-core`",
            ),
        ] {
            dir.write("Cargo.toml", &bad_root)?;
            let err = super::check_verin_pin_parity(&dir.path)
                .err()
                .ok_or_else(|| format!("expected failure for root manifest:\n{bad_root}"))?;
            assert!(
                err.contains(expected_err),
                "expected error containing `{expected_err}` for root manifest:\n{bad_root}\ngot: {err}"
            );
        }

        // Short SHA must fail specifically on 40-char SHA validation even when root,
        // xtask, and docs all agree on the same short SHA.
        dir.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n[workspace.dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", rev = \"125026e\", default-features = false }\n",
        )?;
        dir.write(
            "xtask/Cargo.toml",
            "[package]\nname = \"xtask\"\n[dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", rev = \"125026e\", default-features = false }\n",
        )?;
        dir.write(
            "docs/verification.md",
            "# Verification\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
        )?;
        dir.write(
            "docs/verin-feature-requests.md",
            "# Requests\n\n- `https://github.com/dkubb/verin.git` rev `125026e`\n",
        )?;
        dir.write("Cargo.lock", &sample_verin_lockfile("125026e"))?;
        dir.write("xtask/Cargo.lock", &sample_verin_lockfile("125026e"))?;
        let short_err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| "expected short SHA to fail 40-char validation".to_owned())?;
        assert!(
            short_err.contains("must be a 40-char lowercase git SHA"),
            "expected 40-char SHA validation error, got: {short_err}"
        );

        Ok(())
    }

    #[test]
    fn verin_pin_parity_rejects_cargo_patch_and_replace_overrides() -> Result<(), String> {
        const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
        let root_ok = format!(
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
        );
        let xtask_ok = format!(
            "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
        );

        let dir = TempDir::new("verin-pin-patch-overrides")?;
        dir.write("Cargo.toml", &root_ok)?;
        dir.write("xtask/Cargo.toml", &xtask_ok)?;
        dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
        )?;
        dir.write(
            "docs/verification.md",
            &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
        )?;
        dir.write(
            "docs/verin-feature-requests.md",
            &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
        )?;
        dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
        dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
        assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

        // Unrelated `[patch.crates-io]` override must still be allowed.
        dir.write(
            "Cargo.toml",
            &format!("{root_ok}\n[patch.crates-io]\nserde = {{ path = \"../local-serde\" }}\n"),
        )?;
        assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

        for (label, patch_block, expected_err) in [
            (
                "root patch on canonical verin git url",
                "[patch.\"https://github.com/dkubb/verin.git\"]\nverin = { path = \"../vs-next\" }\n",
                "forbids `[patch.",
            ),
            (
                "root patch on verin git url without .git",
                "[patch.\"https://github.com/dkubb/verin\"]\nverin-core = { path = \"../vs-next/crates/verin-core\" }\n",
                "forbids `[patch.",
            ),
            (
                "root patch.crates-io targeting verin-core",
                "[patch.crates-io]\nverin-core = { path = \"../vs-next/crates/verin-core\" }\n",
                "forbids `[patch.",
            ),
            (
                "root patch.crates-io renamed verin-macros",
                "[patch.crates-io]\nvm = { package = \"verin-macros\", path = \"../local\" }\n",
                "forbids `[patch.",
            ),
            (
                "root patch.crates-io redirecting to dkubb/verin branch",
                "[patch.crates-io]\nfoo = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }\n",
                "forbids `[patch.",
            ),
            (
                "root legacy replace targeting verin",
                "[replace]\n\"verin:0.0.0\" = { path = \"../vs-next\" }\n",
                "forbids `[replace]`",
            ),
        ] {
            dir.write("Cargo.toml", &format!("{root_ok}\n{patch_block}"))?;
            let err = super::check_verin_pin_parity(&dir.path)
                .err()
                .ok_or_else(|| format!("expected override failure for `{label}`"))?;
            assert!(
                err.contains(expected_err),
                "case `{label}` expected `{expected_err}`, got: {err}"
            );
        }
        dir.write("Cargo.toml", &root_ok)?;

        // xtask `[patch]` targeting Verin must also fail.
        dir.write(
            "xtask/Cargo.toml",
            &format!(
                "{xtask_ok}\n[patch.\"https://github.com/dkubb/verin.git\"]\nverin = {{ path = \"../vs-next\" }}\n"
            ),
        )?;
        let xtask_err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| "expected xtask patch override to fail".to_owned())?;
        assert!(xtask_err.contains("forbids `[patch."), "unexpected error: {xtask_err}");
        Ok(())
    }

    #[test]
    fn verin_pin_parity_verifies_root_and_xtask_lockfiles() -> Result<(), String> {
        const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
        const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
        let root_ok = format!(
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
        );
        let xtask_ok = format!(
            "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
        );
        let lock_ok = sample_verin_lockfile(REV);

        let dir = TempDir::new("verin-pin-lockfiles")?;
        dir.write("Cargo.toml", &root_ok)?;
        dir.write("xtask/Cargo.toml", &xtask_ok)?;
        dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
        )?;
        dir.write(
            "docs/verification.md",
            &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
        )?;
        dir.write(
            "docs/verin-feature-requests.md",
            &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
        )?;
        dir.write("Cargo.lock", &lock_ok)?;
        dir.write("xtask/Cargo.lock", &lock_ok)?;
        assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

        for lock_rel in ["Cargo.lock", "xtask/Cargo.lock"] {
            for (label, bad_lock, expected_err) in [
                (
                    "local path without source",
                    "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\n"
                        .to_owned(),
                    "local path / missing source",
                ),
                ("drifted rev", sample_verin_lockfile(OTHER_REV), "instead of"),
                (
                    "branch source instead of rev",
                    format!(
                        "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"git+https://github.com/dkubb/verin.git?branch=main#{REV}\"\n"
                    ),
                    "instead of",
                ),
                (
                    "url missing .git suffix",
                    format!(
                        "version = 4\n\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"git+https://github.com/dkubb/verin?rev={REV}#{REV}\"\n"
                    ),
                    "instead of",
                ),
                (
                    "extra verin-core from local path",
                    format!("{lock_ok}\n[[package]]\nname = \"verin-core\"\nversion = \"0.0.1\"\n"),
                    "resolves `verin-core`",
                ),
                (
                    "missing verin entry",
                    "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n"
                        .to_owned(),
                    "does not contain a resolved `verin` package entry",
                ),
            ] {
                dir.write(lock_rel, &bad_lock)?;
                let err = super::check_verin_pin_parity(&dir.path)
                    .err()
                    .ok_or_else(|| format!("expected `{lock_rel}` failure for `{label}`"))?;
                assert!(
                    err.contains(expected_err),
                    "`{lock_rel}` case `{label}` expected `{expected_err}`, got: {err}"
                );
            }
            dir.write(lock_rel, &lock_ok)?;
        }

        // Missing lockfile itself must fail closed.
        fs::remove_file(dir.path.join("xtask/Cargo.lock"))
            .map_err(|err| format!("failed to remove xtask/Cargo.lock: {err}"))?;
        let missing_err = super::check_verin_pin_parity(&dir.path)
            .err()
            .ok_or_else(|| "expected missing xtask/Cargo.lock to fail".to_owned())?;
        assert!(missing_err.contains("xtask/Cargo.lock"), "unexpected error: {missing_err}");
        Ok(())
    }

    #[test]
    fn verin_pin_parity_validates_both_docs_independently() -> Result<(), String> {
        const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
        const OTHER_REV: &str = "125026ed390ff25d6d20344377719a699ed61cb9";
        let root_ok = format!(
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"xtask\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
        );
        let xtask_ok = format!(
            "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
        );
        let doc_ok = format!("# Pin\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n");

        let dir = TempDir::new("verin-pin-docs-independent")?;
        dir.write("Cargo.toml", &root_ok)?;
        dir.write("xtask/Cargo.toml", &xtask_ok)?;
        dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true }\n",
        )?;
        dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
        dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
        dir.write("docs/verification.md", &doc_ok)?;
        dir.write("docs/verin-feature-requests.md", &doc_ok)?;
        assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));

        for doc_rel in ["docs/verification.md", "docs/verin-feature-requests.md"] {
            for (label, bad_doc, expected_err) in [
                (
                    "stale 40-char rev",
                    format!("# Pin\n\n- `https://github.com/dkubb/verin.git` rev `{OTHER_REV}`\n"),
                    "exact pinned `verin` rev",
                ),
                (
                    "missing rev",
                    "# Pin\n\n- `https://github.com/dkubb/verin.git`\n".to_owned(),
                    "exact pinned `verin` rev",
                ),
                (
                    "missing git url",
                    format!("# Pin\n\n- rev `{REV}`\n"),
                    "must reference `https://github.com/dkubb/verin.git`",
                ),
                (
                    "legacy .tools/verin-pin marker",
                    format!(
                        "# Pin\n\n- `.tools/verin-pin` `https://github.com/dkubb/verin.git` `{REV}`\n"
                    ),
                    "legacy `.tools/verin-pin`",
                ),
            ] {
                dir.write(doc_rel, &bad_doc)?;
                let err = super::check_verin_pin_parity(&dir.path)
                    .err()
                    .ok_or_else(|| format!("expected `{doc_rel}` failure for `{label}`"))?;
                assert!(
                    err.contains(doc_rel) && err.contains(expected_err),
                    "`{doc_rel}` case `{label}` expected `{doc_rel}` and `{expected_err}`, got: {err}"
                );
            }

            fs::remove_file(dir.path.join(doc_rel))
                .map_err(|err| format!("failed to remove `{doc_rel}`: {err}"))?;
            let missing_err = super::check_verin_pin_parity(&dir.path)
                .err()
                .ok_or_else(|| format!("expected missing `{doc_rel}` to fail"))?;
            assert!(
                missing_err.contains(doc_rel),
                "missing `{doc_rel}` error should name file, got: {missing_err}"
            );

            dir.write(doc_rel, &doc_ok)?;
            assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));
        }

        Ok(())
    }

    #[test]
    fn public_trait_manifest_is_sorted_and_unique() {
        for pair in super::PUBLIC_TRAIT_MANIFEST.windows(2) {
            let a = (pair[0].crate_name, pair[0].trait_name);
            let b = (pair[1].crate_name, pair[1].trait_name);
            assert!(a < b, "PUBLIC_TRAIT_MANIFEST unsorted or duplicate: `{a:?}` >= `{b:?}`");
        }
    }

    #[test]
    fn port_parity_rejects_unclassified_pub_trait_and_stale_manifest_entry() -> Result<(), String> {
        let dir = TempDir::new("port-parity-manifest")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub trait PureDomain {}\n#[cfg(test)]\npub trait TestOnlyTrait {}\n",
        )?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "use demo_rt::ClockPort;\nstruct SimClock;\nimpl ClockPort for SimClock {}\n",
        )?;

        let valid_manifest = [
            super::PublicTraitManifestEntry {
                crate_name: "demo-rt",
                trait_name: "ClockPort",
                kind: super::PublicTraitKind::Port,
            },
            super::PublicTraitManifestEntry {
                crate_name: "demo-rt",
                trait_name: "PureDomain",
                kind: super::PublicTraitKind::DomainTrait,
            },
        ];
        assert_eq!(super::check_port_parity_with(&dir.path, &valid_manifest), Ok(()));

        // Adding a new unclassified `pub trait` must fail loudly.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub trait PureDomain {}\npub trait SneakyPort {}\n",
        )?;
        let unclassified_err = super::check_port_parity_with(&dir.path, &valid_manifest)
            .err()
            .ok_or_else(|| "expected unclassified pub trait to fail".to_owned())?;
        assert!(
            unclassified_err.contains("SneakyPort") && unclassified_err.contains("unclassified"),
            "unexpected error: {unclassified_err}"
        );

        // Removing a trait declared in the manifest must fail as a stale entry.
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        let stale_err = super::check_port_parity_with(&dir.path, &valid_manifest)
            .err()
            .ok_or_else(|| "expected stale manifest entry to fail".to_owned())?;
        assert!(
            stale_err.contains("PureDomain") && stale_err.contains("stale"),
            "unexpected error: {stale_err}"
        );

        // Also detect `pub trait` declarations brought in via `include!()`.
        dir.write("crates/demo-rt/src/extra.inc", "pub trait IncludedPort {}\n")?;
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub trait PureDomain {}\ninclude!(\"extra.inc\");\n",
        )?;
        let inc_err = super::check_port_parity_with(&dir.path, &valid_manifest)
            .err()
            .ok_or_else(|| "expected included pub trait to fail".to_owned())?;
        assert!(inc_err.contains("IncludedPort"), "unexpected error: {inc_err}");

        Ok(())
    }

    #[test]
    fn port_parity_rejects_missing_or_shadowed_sim_impl_and_accepts_aliases() -> Result<(), String>
    {
        let dir = TempDir::new("port-parity-sim-impls")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub trait StoragePort {}\npub trait TransportPort {}\n",
        )?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;

        let manifest = [
            super::PublicTraitManifestEntry {
                crate_name: "demo-rt",
                trait_name: "ClockPort",
                kind: super::PublicTraitKind::Port,
            },
            super::PublicTraitManifestEntry {
                crate_name: "demo-rt",
                trait_name: "StoragePort",
                kind: super::PublicTraitKind::Port,
            },
            super::PublicTraitManifestEntry {
                crate_name: "demo-rt",
                trait_name: "TransportPort",
                kind: super::PublicTraitKind::Port,
            },
        ];

        // Local shadowing trait (including alongside `use demo_rt::*;`) and `#[cfg(test)]` impl
        // must NOT satisfy parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "use demo_rt::*;\n",
                "trait ClockPort {}\n",
                "struct FakeClock;\n",
                "impl ClockPort for FakeClock {}\n",
                "mod shadowed_super {\n",
                "    use super::*;\n",
                "    trait TransportPort {}\n",
                "    struct LocalTransport;\n",
                "    impl TransportPort for LocalTransport {}\n",
                "}\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use demo_rt::StoragePort;\n",
                "    struct TestStore;\n",
                "    impl StoragePort for TestStore {}\n",
                "}\n",
            ),
        )?;
        let missing_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected missing sim port impls to fail".to_owned())?;
        assert!(
            missing_err.contains("demo-rt::ClockPort")
                && missing_err.contains("demo-rt::StoragePort")
                && missing_err.contains("demo-rt::TransportPort"),
            "unexpected error: {missing_err}"
        );

        // Path-qualified, renamed-trait alias, and aliased-crate `impl` blocks must all pass.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "use demo_rt::ClockPort as SimClockTrait;\n",
                "use demo_rt as rt;\n",
                "struct SimClock;\n",
                "impl SimClockTrait for SimClock {}\n",
                "struct SimStore;\n",
                "impl rt::StoragePort for SimStore {}\n",
                "include!(\"transport_impl.inc\");\n",
            ),
        )?;
        dir.write(
            "crates/symbiote-sim/src/transport_impl.inc",
            "struct SimTransport;\nimpl ::demo_rt::TransportPort for SimTransport {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));
        Ok(())
    }

    #[test]
    fn port_parity_ignores_disconnected_and_test_only_included_or_inner_cfg_files()
    -> Result<(), String> {
        let dir = TempDir::new("port-parity-reachability")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        // Disconnected file in `demo-rt/src/` must not trigger an unclassified pub trait error.
        dir.write("crates/demo-rt/src/orphan.rs", "pub trait OrphanTrait {}\n")?;
        // Inner `#![cfg(test)]` module must not register a production trait.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\nmod test_only;\n#[cfg(test)]\nmod test_parent;\n",
        )?;
        dir.write(
            "crates/demo-rt/src/test_only.rs",
            "#![cfg(test)]\npub trait InnerCfgTrait {}\n",
        )?;
        dir.write("crates/demo-rt/src/test_parent.rs", "mod nested_test;\n")?;
        dir.write(
            "crates/demo-rt/src/test_parent/nested_test.rs",
            "pub trait NestedTestTrait {}\n",
        )?;

        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        // `#[cfg(test)] include!("test_clock.rs");` and disconnected `orphan_clock.rs` must NOT satisfy parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "#[cfg(test)]\ninclude!(\"test_clock.rs\");\nmod inner_test_clock;\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/test_clock.rs",
            "struct FakeClock;\nimpl demo_rt::ClockPort for FakeClock {}\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/orphan_clock.rs",
            "struct OrphanClock;\nimpl demo_rt::ClockPort for OrphanClock {}\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/inner_test_clock.rs",
            "#![cfg(test)]\nstruct InnerClock;\nimpl demo_rt::ClockPort for InnerClock {}\n",
        )?;

        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];
        let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected test-only and disconnected sim files to fail parity".to_owned()
        })?;
        assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

        // Out-of-line `mod child;` must inherit parent `use` alias for `use super::RealPort;`.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "use demo_rt::ClockPort as RealPort;\nmod child;\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/child.rs",
            "use super::RealPort;\nstruct ChildClock;\nimpl RealPort for ChildClock {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));
        Ok(())
    }

    #[test]
    fn port_parity_handles_cfg_any_cfg_attr_concat_literals_and_macro_rules_fail_closed()
    -> Result<(), String> {
        let dir = TempDir::new("port-parity-cfg-and-include")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // `#[cfg(any())]` and `#[cfg_attr(all(), cfg(test))]` must NOT credit production parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "#[cfg(any())]\n",
                "impl demo_rt::ClockPort for () {}\n",
                "#[cfg_attr(all(), cfg(test))]\n",
                "impl demo_rt::ClockPort for u8 {}\n",
                "#[cfg_attr(not(test), cfg_attr(all(), cfg(any())))]\n",
                "impl demo_rt::ClockPort for u16 {}\n",
            ),
        )?;
        let cfg_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected cfg(any()) and cfg_attr(all(), cfg(test)) to fail".to_owned()
            })?;
        assert!(cfg_err.contains("demo-rt::ClockPort"), "unexpected error: {cfg_err}");

        // Valid sim impl for the remaining trait-discovery checks.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
        )?;

        // Numeric/char/bool literals inside `include!(concat!(...))` must be discovered.
        dir.write("crates/demo-rt/src/ports1xtrue.inc", "pub trait ConcatPort {}\n")?;
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\ninclude!(concat!(\"ports\", 1, 'x', true, \".inc\"));\n",
        )?;
        let concat_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected concat literal include pub trait to fail".to_owned())?;
        assert!(concat_err.contains("ConcatPort"), "unexpected error: {concat_err}");

        // `#[cfg_attr(feature = "alternate", path = "alternate.inc")] mod ports;` must be discovered.
        dir.write("crates/demo-rt/src/ports.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/demo-rt/src/alternate.inc", "pub trait AlternatePort {}\n")?;
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "#[cfg_attr(feature = \"alternate\", path = \"alternate.inc\")]\nmod ports;\n",
        )?;
        let alt_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected cfg_attr path alternate module pub trait to fail".to_owned()
            })?;
        assert!(alt_err.contains("AlternatePort"), "unexpected error: {alt_err}");

        // Unsupported `include!` expression must fail closed.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\ninclude!(env!(\"OUT_DIR\"));\n",
        )?;
        let inc_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected unsupported include! to fail closed".to_owned())?;
        assert!(inc_err.contains("unsupported `include!`"), "unexpected error: {inc_err}");

        // `macro_rules!` generating a `pub trait` must fail closed.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub trait ClockPort {}\n",
                "macro_rules! mk_port { () => { pub trait HiddenPort {} }; }\n",
                "mk_port!();\n",
            ),
        )?;
        let mac_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected macro_rules! trait generator to fail closed".to_owned())?;
        assert!(
            mac_err.contains("unsupported item macro invocation `mk_port!`"),
            "unexpected error: {mac_err}"
        );

        Ok(())
    }

    #[test]
    fn port_parity_rejects_duplicate_pub_trait_names_and_requires_exact_module_path()
    -> Result<(), String> {
        let dir = TempDir::new("port-parity-module-identity")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // Two distinct `pub trait ClockPort` declarations across modules must NOT collapse.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub mod v2 {\n    pub trait ClockPort {}\n}\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
        )?;
        let dup_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected duplicate pub trait in separate modules to fail".to_owned())?;
        assert!(
            dup_err.contains("ambiguous duplicate `pub trait ClockPort`")
                && dup_err.contains("demo-rt::v2"),
            "unexpected error: {dup_err}"
        );

        // Single module-scoped trait without root re-export must reject wrong module path impls.
        dir.write("crates/demo-rt/src/lib.rs", "pub mod v2 {\n    pub trait ClockPort {}\n}\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct SimClock;\nimpl demo_rt::v1::ClockPort for SimClock {}\n",
        )?;
        let wrong_mod_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected wrong module path impl to fail parity".to_owned())?;
        assert!(wrong_mod_err.contains("demo-rt::ClockPort"), "unexpected error: {wrong_mod_err}");

        // Exact defining module path satisfies parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct SimClock;\nimpl demo_rt::v2::ClockPort for SimClock {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        Ok(())
    }

    #[test]
    fn concrete_port_manifests_are_sorted_and_unique() {
        for pair in super::CONCRETE_REAL_WORLD_PORTS.windows(2) {
            let a = (pair[0].crate_name, pair[0].type_name);
            let b = (pair[1].crate_name, pair[1].type_name);
            assert!(a < b, "CONCRETE_REAL_WORLD_PORTS unsorted or duplicate: `{a:?}` >= `{b:?}`");
        }
        for pair in super::COMPOSITION_ROOT_ALLOWLIST.windows(2) {
            assert!(
                pair[0].rel_file < pair[1].rel_file,
                "COMPOSITION_ROOT_ALLOWLIST unsorted: `{}` >= `{}`",
                pair[0].rel_file,
                pair[1].rel_file
            );
        }
        for entry in super::COMPOSITION_ROOT_ALLOWLIST {
            for pair in entry.allowed_ports.windows(2) {
                assert!(
                    pair[0] < pair[1],
                    "allowed_ports for `{}` unsorted: `{}` >= `{}`",
                    entry.rel_file,
                    pair[0],
                    pair[1]
                );
            }
        }
    }

    fn setup_composition_root_fixture(label: &str) -> Result<TempDir, String> {
        let dir = TempDir::new(label)?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub mod clock;\npub use clock::SystemClock;\n")?;
        dir.write(
            "crates/demo-rt/src/clock.rs",
            concat!(
                "pub trait ClockPort { fn now(&self) -> u64; }\n",
                "#[derive(Clone, Default)]\n",
                "pub struct SystemClock;\n",
                "impl SystemClock {\n",
                "    pub fn new() -> Self { SystemClock }\n",
                "    pub fn read_readonly() -> u64 { 0 }\n",
                "}\n",
                "impl ClockPort for SystemClock {\n",
                "    fn now(&self) -> u64 { 0 }\n",
                "}\n",
            ),
        )?;
        dir.write("crates/demo-cli/Cargo.toml", "[package]\nname = \"demo-cli\"\n")?;
        dir.write(
            "crates/demo-cli/src/lib.rs",
            "pub mod runner;\npub use runner::StdProcessRunner;\n",
        )?;
        dir.write(
            "crates/demo-cli/src/runner.rs",
            "pub struct StdProcessRunner;\nimpl StdProcessRunner { pub fn new() -> Self { Self } }\n",
        )?;
        dir.write("crates/demo-core/Cargo.toml", "[package]\nname = \"demo-core\"\n")?;
        dir.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use demo_rt::SystemClock;\n",
                "pub struct Service<C = SystemClock>(C);\n",
                "pub fn accept_clock(clock: &SystemClock) -> u64 {\n",
                "    #[cfg(test)]\n",
                "    demo_rt::SystemClock::new();\n",
                "    #[cfg(any())]\n",
                "    demo_cli::StdProcessRunner::new();\n",
                "    match 0u8 {\n",
                "        #[cfg(test)]\n",
                "        1 => { let _ = demo_rt::SystemClock::new(); }\n",
                "        _ => {}\n",
                "    }\n",
                "    let _ = SystemClock::read_readonly();\n",
                "    <SystemClock as demo_rt::clock::ClockPort>::now(clock)\n",
                "}\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use demo_rt::SystemClock;\n",
                "    use demo_cli::StdProcessRunner;\n",
                "    fn ok_in_cfg_test() {\n",
                "        let _ = SystemClock::new();\n",
                "        let _ = StdProcessRunner::new();\n",
                "    }\n",
                "}\n",
            ),
        )?;
        dir.write(
            "crates/demo-core/tests/integration.rs",
            "fn ok_in_tests_dir() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        dir.write("apps/demo-app/Cargo.toml", "[package]\nname = \"demo-app\"\n")?;
        dir.write(
            "apps/demo-app/src/lib.rs",
            concat!(
                "use demo_rt::SystemClock;\n",
                "use demo_cli::StdProcessRunner;\n",
                "pub fn wire() {\n",
                "    let _ = SystemClock::new();\n",
                "    let _ = StdProcessRunner::new();\n",
                "}\n",
            ),
        )?;
        Ok(dir)
    }

    #[test]
    fn composition_root_isolation_rejects_non_root_construction_and_allows_roots_and_tests()
    -> Result<(), String> {
        let dir = setup_composition_root_fixture("composition-root-isolation")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        assert_eq!(
            super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
            Ok(())
        );

        for (label, snippet, expected_port) in [
            (
                "associated constructor",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::new(); }\n",
                "demo-rt::SystemClock",
            ),
            (
                "qualified constructor",
                "pub fn bad() { let _ = demo_cli::StdProcessRunner::new(); }\n",
                "demo-cli::StdProcessRunner",
            ),
            (
                "unit struct expression",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock; }\n",
                "demo-rt::SystemClock",
            ),
            (
                "aliased import",
                "use demo_rt::SystemClock as Clock;\npub fn bad() { let _ = Clock::new(); }\n",
                "demo-rt::SystemClock",
            ),
            (
                "type alias",
                "type MyRunner = demo_cli::StdProcessRunner;\npub fn bad() { let _ = MyRunner::new(); }\n",
                "demo-cli::StdProcessRunner",
            ),
            (
                "out-of-order chained type aliases",
                "type A = B;\ntype B = demo_rt::SystemClock;\npub fn bad() { let _ = A::new(); }\n",
                "demo-rt::SystemClock",
            ),
            (
                "out-of-order chained type aliases through glob",
                "use demo_rt::*;\ntype A = B;\ntype B = SystemClock;\npub fn bad() { let _ = A::new(); }\n",
                "demo-rt::SystemClock",
            ),
            (
                "qualified self trait default",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = <SystemClock as Default>::default(); }\n",
                "demo-rt::SystemClock",
            ),
            (
                "glob multi-segment associated constructor",
                "use demo_rt::*;\npub fn bad() { let _ = SystemClock::new(); }\n",
                "demo-rt::SystemClock",
            ),
            (
                "direct super path expression",
                "use demo_rt::SystemClock as Real;\nmod child { pub fn bad() { let _ = super::Real::new(); } }\n",
                "demo-rt::SystemClock",
            ),
            (
                "macro argument",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = vec![SystemClock::new()]; }\n",
                "demo-rt::SystemClock",
            ),
            (
                "repeat-form macro argument",
                "pub fn bad() { let _ = vec![demo_rt::SystemClock::new(); 2]; }\n",
                "demo-rt::SystemClock",
            ),
            (
                "matches macro expression argument",
                "pub fn bad() { let _ = matches!(demo_rt::SystemClock::new(), _); }\n",
                "demo-rt::SystemClock",
            ),
        ] {
            dir.write("crates/demo-core/src/lib.rs", snippet)?;
            let err =
                super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
                    .err()
                    .ok_or_else(|| format!("expected `{label}` to fail composition-root check"))?;
            assert!(
                err.contains("crates/demo-core/src/lib.rs") && err.contains(expected_port),
                "case `{label}` expected path and `{expected_port}`, got: {err}"
            );
        }

        Ok(())
    }

    #[test]
    fn composition_root_isolation_enforces_shrinking_allowlist_and_valid_definitions()
    -> Result<(), String> {
        let dir = setup_composition_root_fixture("composition-root-stale")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        // Stale allowance must fail once the file stops constructing that concrete port.
        dir.write(
            "apps/demo-app/src/lib.rs",
            "use demo_rt::SystemClock;\npub fn wire() { let _ = SystemClock::new(); }\n",
        )?;
        let stale_err =
            super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| "expected stale composition-root allowance to fail".to_owned())?;
        assert!(
            stale_err.contains("stale `COMPOSITION_ROOT_ALLOWLIST`")
                && stale_err.contains("StdProcessRunner"),
            "unexpected error: {stale_err}"
        );

        // Stale concrete port definition must fail if renamed or removed.
        dir.write("crates/demo-rt/src/clock.rs", "pub struct RenamedClock;\n")?;
        let def_err =
            super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| "expected missing concrete port definition to fail".to_owned())?;
        assert!(
            def_err.contains("stale `CONCRETE_REAL_WORLD_PORTS`")
                && def_err.contains("SystemClock"),
            "unexpected error: {def_err}"
        );

        Ok(())
    }

    #[test]
    fn composition_root_isolation_inherits_parent_scope_into_out_of_line_child_and_skips_test_files()
    -> Result<(), String> {
        let dir = setup_composition_root_fixture("composition-root-out-of-line-parent")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        // Disconnected or `#![cfg(test)]` files under `src/` must not false-positive.
        dir.write(
            "crates/demo-core/src/orphan.rs",
            "pub fn ok_orphan() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        dir.write(
            "crates/demo-core/src/lib.rs",
            "mod test_only;\n#[cfg(test)]\ninclude!(\"test_inc.rs\");\n",
        )?;
        dir.write(
            "crates/demo-core/src/test_only.rs",
            "#![cfg(test)]\npub fn ok() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        dir.write(
            "crates/demo-core/src/test_inc.rs",
            "pub fn ok_inc() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        assert_eq!(
            super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
            Ok(())
        );

        // Out-of-line `mod child;` using `use super::Real;` must detect the concrete constructor.
        dir.write(
            "crates/demo-core/src/lib.rs",
            "use demo_rt::SystemClock as Real;\nmod child;\n",
        )?;
        dir.write(
            "crates/demo-core/src/child.rs",
            "use super::Real;\npub fn bad() { let _ = Real::new(); }\n",
        )?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected out-of-line child super alias to fail".to_owned())?;
        assert!(
            err.contains("crates/demo-core/src/child.rs") && err.contains("demo-rt::SystemClock"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    #[test]
    fn composition_root_isolation_scans_nested_constructors_inside_exempt_struct_literals()
    -> Result<(), String> {
        let dir = setup_composition_root_fixture("composition-root-nested-struct")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        for (label, runner_src) in [
            (
                "explicit exempt struct literal field",
                concat!(
                    "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                    "impl StdProcessRunner {\n",
                    "    pub fn new() -> Self {\n",
                    "        crate::StdProcessRunner { clock: demo_rt::SystemClock::new() }\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "Self exempt struct literal field",
                concat!(
                    "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                    "impl crate::StdProcessRunner {\n",
                    "    pub fn new() -> Self {\n",
                    "        Self { clock: demo_rt::SystemClock::new() }\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "exempt struct literal rest base expression",
                concat!(
                    "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                    "fn mk(_c: demo_rt::SystemClock) -> StdProcessRunner { loop {} }\n",
                    "impl crate::StdProcessRunner {\n",
                    "    pub fn new() -> Self {\n",
                    "        Self { ..mk(demo_rt::SystemClock::new()) }\n",
                    "    }\n",
                    "}\n",
                ),
            ),
        ] {
            dir.write("crates/demo-cli/src/runner.rs", runner_src)?;
            let err =
                super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
                    .err()
                    .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
            assert!(
                err.contains("crates/demo-cli/src/runner.rs")
                    && err.contains("demo-rt::SystemClock"),
                "case `{label}` expected runner.rs and SystemClock, got: {err}"
            );
        }

        Ok(())
    }

    #[test]
    fn custom_cargo_roots_resolve_child_modules_relative_to_root_parent() -> Result<(), String> {
        // Port parity: `[lib] path = "src/entry.rs"` resolves `mod child;` to `src/child.rs`,
        // NOT `src/entry/child.rs`, in both trait discovery and simulator impl discovery.
        let dir = TempDir::new("custom-cargo-root-parity")?;
        dir.write(
            "crates/demo-rt/Cargo.toml",
            "[package]\nname = \"demo-rt\"\n\n[lib]\npath = \"src/entry.rs\"\n",
        )?;
        dir.write("crates/demo-rt/src/entry.rs", "pub mod child;\npub use child::ClockPort;\n")?;
        dir.write("crates/demo-rt/src/child.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/demo-rt/src/entry/child.rs", "pub trait OrphanNestedTrait {}\n")?;

        dir.write(
            "crates/symbiote-sim/Cargo.toml",
            "[package]\nname = \"symbiote-sim\"\n\n[lib]\npath = \"src/entry.rs\"\n",
        )?;
        dir.write("crates/symbiote-sim/src/entry.rs", "mod child;\n")?;
        // Only `src/entry/child.rs` exists initially: must NOT satisfy parity.
        dir.write(
            "crates/symbiote-sim/src/entry/child.rs",
            "struct FakeClock;\nimpl demo_rt::ClockPort for FakeClock {}\n",
        )?;

        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];
        let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected disconnected src/entry/child.rs impl to fail parity".to_owned()
        })?;
        assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

        // Real sibling `src/child.rs` satisfies parity.
        dir.write(
            "crates/symbiote-sim/src/child.rs",
            "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Composition-root isolation: custom `[lib] path` and `[[bin]] path` resolve `mod child;`
        // to `src/child.rs`.
        let comp = setup_composition_root_fixture("custom-cargo-root-comp")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        comp.write(
            "crates/demo-core/Cargo.toml",
            "[package]\nname = \"demo-core\"\n\n[lib]\npath = \"src/entry.rs\"\n",
        )?;
        comp.write("crates/demo-core/src/entry.rs", "mod child;\n")?;
        comp.write(
            "crates/demo-core/src/child.rs",
            "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        let lib_err =
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| "expected custom lib root child violation to fail".to_owned())?;
        assert!(
            lib_err.contains("crates/demo-core/src/child.rs")
                && lib_err.contains("demo-rt::SystemClock"),
            "unexpected error: {lib_err}"
        );

        comp.write(
            "crates/demo-core/Cargo.toml",
            "[package]\nname = \"demo-core\"\nautolib = false\nautobins = false\n\n[[bin]]\nname = \"tool\"\npath = \"src/custom_bin.rs\"\n",
        )?;
        comp.write("crates/demo-core/src/custom_bin.rs", "mod bin_child;\n")?;
        comp.write(
            "crates/demo-core/src/bin_child.rs",
            "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        let bin_err =
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| "expected custom bin root child violation to fail".to_owned())?;
        assert!(
            bin_err.contains("crates/demo-core/src/bin_child.rs")
                && bin_err.contains("demo-rt::SystemClock"),
            "unexpected error: {bin_err}"
        );

        Ok(())
    }

    #[test]
    fn autolib_and_autobins_false_exclude_orphan_default_targets() -> Result<(), String> {
        let dir = TempDir::new("autolib-autobins-false")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        // Orphan `src/lib.rs` in `symbiote-sim` with `autolib = false` must NOT satisfy parity.
        dir.write(
            "crates/symbiote-sim/Cargo.toml",
            "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct OrphanSim;\nimpl demo_rt::ClockPort for OrphanSim {}\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/main.rs",
            "struct OrphanBinSim;\nimpl demo_rt::ClockPort for OrphanBinSim {}\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/bin/extra.rs",
            "struct OrphanExtraSim;\nimpl demo_rt::ClockPort for OrphanExtraSim {}\n",
        )?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];
        let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected autolib=false and autobins=false orphan targets to fail parity".to_owned()
        })?;
        assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

        // Explicit `[[bin]] name = "tool"` (not matching package name) must NOT admit orphan
        // `src/main.rs` when `autobins = false`.
        dir.write(
            "crates/symbiote-sim/Cargo.toml",
            "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n\n[[bin]]\nname = \"tool\"\n",
        )?;
        dir.write("crates/symbiote-sim/src/bin/tool.rs", "fn main() {}\n")?;
        let named_bin_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected named bin not to admit orphan src/main.rs".to_owned())?;
        assert!(named_bin_err.contains("demo-rt::ClockPort"), "unexpected error: {named_bin_err}");

        // Explicit `[lib]` table without `path` still enables default `src/lib.rs`.
        dir.write(
            "crates/symbiote-sim/Cargo.toml",
            "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n\n[lib]\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Composition-root isolation also ignores orphan `src/lib.rs` when `autolib = false`.
        let comp = setup_composition_root_fixture("autolib-false-comp")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];
        comp.write(
            "crates/demo-core/Cargo.toml",
            "[package]\nname = \"demo-core\"\nautolib = false\nautobins = false\n",
        )?;
        comp.write(
            "crates/demo-core/src/lib.rs",
            "pub fn orphan() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );

        Ok(())
    }

    #[test]
    fn literal_boolean_cfg_and_cfg_attr_predicates_are_evaluated_explicitly() -> Result<(), String>
    {
        let dir = TempDir::new("literal-bool-cfg")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // `#[cfg(false)]`, `#[cfg(not(true))]`, and `#[cfg_attr(true, cfg(false))]` must NOT
        // satisfy parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "#[cfg(false)]\n",
                "impl demo_rt::ClockPort for () {}\n",
                "#[cfg(not(true))]\n",
                "impl demo_rt::ClockPort for u8 {}\n",
                "#[cfg_attr(true, cfg(false))]\n",
                "impl demo_rt::ClockPort for u16 {}\n",
                "#[cfg_attr(false, path = \"dead_impl.rs\")]\n",
                "mod m;\n",
            ),
        )?;
        dir.write("crates/symbiote-sim/src/dead_impl.rs", "impl demo_rt::ClockPort for u32 {}\n")?;
        dir.write("crates/symbiote-sim/src/m.rs", "")?;
        let false_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected cfg(false) impls not to satisfy parity".to_owned())?;
        assert!(false_err.contains("demo-rt::ClockPort"), "unexpected error: {false_err}");

        // `#[cfg_attr(true, path = "alternate.rs")]` MUST load `alternate.rs` and skip the
        // unreachable default `m.rs`, and `#[cfg_attr(false, cfg(test))]` keeps the impl live.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "#[cfg_attr(true, path = \"alternate.rs\")]\nmod m;\n",
        )?;
        dir.write("crates/symbiote-sim/src/m.rs", "impl demo_rt::ClockPort for u32 {}\n")?;
        dir.write("crates/symbiote-sim/src/alternate.rs", "")?;
        let alt_miss =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected unreachable default m.rs under cfg_attr(true, path=...) to fail"
                    .to_owned()
            })?;
        assert!(alt_miss.contains("demo-rt::ClockPort"), "unexpected error: {alt_miss}");

        dir.write(
            "crates/symbiote-sim/src/alternate.rs",
            "#[cfg(true)]\n#[cfg_attr(false, cfg(test))]\nimpl demo_rt::ClockPort for u32 {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Trait discovery also honors `#[cfg_attr(true, path = "alternate.rs")]`.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "#[cfg_attr(true, path = \"alt_trait.rs\")]\nmod m;\n",
        )?;
        dir.write("crates/demo-rt/src/m.rs", "pub trait UnreachableTrait {}\n")?;
        dir.write("crates/demo-rt/src/alt_trait.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::m::ClockPort for () {}\n")?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        Ok(())
    }

    #[test]
    fn contradictory_inherited_cfg_and_complementary_cfg_attr_paths_are_excluded()
    -> Result<(), String> {
        let dir = TempDir::new("contradictory-inherited-cfg")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // Contradictory parent `#[cfg(feature = "x")] mod child;` and child
        // `#[cfg(not(feature = "x"))] impl demo_rt::ClockPort` must NOT satisfy parity.
        dir.write("crates/symbiote-sim/src/lib.rs", "#[cfg(feature = \"x\")]\nmod child;\n")?;
        dir.write(
            "crates/symbiote-sim/src/child.rs",
            "#[cfg(not(feature = \"x\"))]\nimpl demo_rt::ClockPort for () {}\n",
        )?;
        let contra_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected contradictory inherited cfg impl to fail parity".to_owned())?;
        assert!(contra_err.contains("demo-rt::ClockPort"), "unexpected error: {contra_err}");

        // Complementary `cfg_attr` path alternatives make the default `child.rs` unreachable.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "#[cfg_attr(feature = \"a\", path = \"alt_a.rs\")]\n",
                "#[cfg_attr(not(feature = \"a\"), path = \"alt_b.rs\")]\n",
                "mod child;\n",
            ),
        )?;
        dir.write("crates/symbiote-sim/src/alt_a.rs", "")?;
        dir.write(
            "crates/symbiote-sim/src/alt_b.rs",
            "#[cfg(feature = \"a\")]\nimpl demo_rt::ClockPort for () {}\n",
        )?;
        dir.write("crates/symbiote-sim/src/child.rs", "impl demo_rt::ClockPort for u8 {}\n")?;
        let comp_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected unreachable default child.rs and contradicted alt_b.rs to fail".to_owned()
            })?;
        assert!(comp_err.contains("demo-rt::ClockPort"), "unexpected error: {comp_err}");

        // Same complementary `cfg_attr` exclusion for trait discovery: unreachable default
        // `ports.rs` must not trigger an unclassified trait error.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "#[cfg_attr(feature = \"a\", path = \"ports_a.rs\")]\n",
                "#[cfg_attr(not(feature = \"a\"), path = \"ports_b.rs\")]\n",
                "pub mod ports;\n",
            ),
        )?;
        dir.write("crates/demo-rt/src/ports_a.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/demo-rt/src/ports_b.rs", "")?;
        dir.write("crates/demo-rt/src/ports.rs", "pub trait UnreachablePort {}\n")?;
        dir.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::ports::ClockPort for () {}\n")?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Composition-root isolation also excludes contradictory inherited cfg blocks.
        let comp = setup_composition_root_fixture("contradictory-cfg-comp")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];
        comp.write("crates/demo-core/src/lib.rs", "#[cfg(feature = \"x\")]\nmod child;\n")?;
        comp.write(
            "crates/demo-core/src/child.rs",
            "#[cfg(not(feature = \"x\"))]\npub fn unreachable() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );

        Ok(())
    }

    #[test]
    fn included_local_declarations_and_imports_update_containing_module_scope() -> Result<(), String>
    {
        let dir = TempDir::new("included-scope-shadowing")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // `include!("local.inc")` declaring `trait ClockPort {}` MUST shadow `use demo_rt::*;`
        // in the containing module.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "use demo_rt::*;\n",
                "include!(\"local.inc\");\n",
                "struct Sim;\n",
                "impl ClockPort for Sim {}\n",
            ),
        )?;
        dir.write("crates/symbiote-sim/src/local.inc", "trait ClockPort {}\n")?;
        let shadow_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected included local trait ClockPort to shadow demo_rt::*".to_owned()
            })?;
        assert!(shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {shadow_err}");

        // Nested include shadowing (`a.inc` -> `b.inc`) also shadows `demo_rt::*`.
        dir.write("crates/symbiote-sim/src/local.inc", "include!(\"nested.inc\");\n")?;
        dir.write("crates/symbiote-sim/src/nested.inc", "trait ClockPort {}\n")?;
        let nested_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected nested included trait ClockPort to shadow demo_rt::*".to_owned()
            })?;
        assert!(nested_err.contains("demo-rt::ClockPort"), "unexpected error: {nested_err}");

        // Included `use` import makes alias visible to enclosing module impls.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "include!(\"imports.inc\");\n",
                "struct Sim;\n",
                "impl RealClock for Sim {}\n",
            ),
        )?;
        dir.write("crates/symbiote-sim/src/imports.inc", "use demo_rt::ClockPort as RealClock;\n")?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Composition-root isolation: included local struct shadows glob, and included type
        // alias resolves in the containing module.
        let comp = setup_composition_root_fixture("included-scope-comp")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];
        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use demo_rt::*;\n",
                "include!(\"shadow.inc\");\n",
                "pub fn ok() { let _ = SystemClock::new(); }\n",
            ),
        )?;
        comp.write(
            "crates/demo-core/src/shadow.inc",
            "struct SystemClock;\nimpl SystemClock { fn new() -> Self { Self } }\n",
        )?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );

        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "include!(\"alias.inc\");\n",
                "pub fn bad() { let _ = IncludedAlias::new(); }\n",
            ),
        )?;
        comp.write(
            "crates/demo-core/src/alias.inc",
            "type IncludedAlias = demo_rt::SystemClock;\n",
        )?;
        let alias_err =
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| "expected included type alias violation to fail".to_owned())?;
        assert!(
            alias_err.contains("crates/demo-core/src/lib.rs")
                && alias_err.contains("demo-rt::SystemClock"),
            "unexpected error: {alias_err}"
        );

        Ok(())
    }

    #[test]
    fn port_parity_resolves_transitive_reexports_and_explicit_glob_shadowing() -> Result<(), String>
    {
        let dir = TempDir::new("port-parity-reexport-identity")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // Explicit external reexport shadows root glob `pub use v2::*;`.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub mod v2 {\n",
                "    pub trait ClockPort {}\n",
                "    pub struct Marker;\n",
                "}\n",
                "pub use v2::*;\n",
                "pub use std::cmp::Eq as ClockPort;\n",
            ),
        )?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "#[derive(PartialEq)]\nstruct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
        let shadow_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected explicit reexport shadowing root glob to reject demo_rt::ClockPort"
                    .to_owned()
            })?;
        assert!(shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {shadow_err}");

        // Leading-colon explicit reexport also shadows root glob.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub mod v2 { pub trait ClockPort {} }\n",
                "pub use v2::*;\n",
                "pub use ::std::cmp::Eq as ClockPort;\n",
            ),
        )?;
        let leading_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected leading-colon explicit reexport to shadow glob".to_owned())?;
        assert!(leading_err.contains("demo-rt::ClockPort"), "unexpected error: {leading_err}");

        // Intermediate module shadowing propagates to root glob.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub mod v2 { pub trait ClockPort {} }\n",
                "pub mod mid {\n",
                "    pub use super::v2::*;\n",
                "    pub use std::cmp::Eq as ClockPort;\n",
                "}\n",
                "pub use mid::*;\n",
            ),
        )?;
        let mid_shadow_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected intermediate module shadowing to block root glob".to_owned()
            })?;
        assert!(
            mid_shadow_err.contains("demo-rt::ClockPort"),
            "unexpected error: {mid_shadow_err}"
        );

        // Legitimate chained reexport through intermediate module succeeds at both root and mid.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "mod inner { pub trait ClockPort {} }\n",
                "pub mod mid { pub use crate::inner::ClockPort; }\n",
                "pub use mid::ClockPort;\n",
            ),
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\nimpl demo_rt::mid::ClockPort for Sim {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Chained glob reexport through intermediate module also succeeds.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "mod inner { pub trait ClockPort {} }\n",
                "pub mod mid { pub use super::inner::*; }\n",
                "pub use mid::*;\n",
            ),
        )?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        Ok(())
    }

    #[test]
    fn composition_root_preserves_multi_segment_glob_candidates_through_type_aliases()
    -> Result<(), String> {
        let comp = setup_composition_root_fixture("multi-seg-glob-alias")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use demo_cli::*;\n",
                "use demo_rt::*;\n",
                "type A = B;\n",
                "type B = clock::SystemClock;\n",
                "pub fn bad() { let _ = A::new(); }\n",
            ),
        )?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| {
                "expected multi-segment glob chained type alias violation to fail".to_owned()
            })?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    #[test]
    fn recursive_super_imports_preserve_all_parent_glob_candidates() -> Result<(), String> {
        let comp = setup_composition_root_fixture("recursive-super-globs")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        // Explicit `use super::SystemClock;` with multiple parent globs (`demo_cli::*` before
        // `demo_rt::*`) must preserve the `demo_rt::SystemClock` candidate.
        comp.write(
            "crates/demo-core/src/lib.rs",
            "use demo_cli::*;\nuse demo_rt::*;\nmod child;\n",
        )?;
        comp.write(
            "crates/demo-core/src/child.rs",
            "use super::SystemClock;\npub fn bad() { let _ = SystemClock::new(); }\n",
        )?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected super import from second parent glob to fail".to_owned())?;
        assert!(
            err.contains("crates/demo-core/src/child.rs") && err.contains("demo-rt::SystemClock"),
            "unexpected error: {err}"
        );

        // Nested `use super::super::Real;` resolves grandparent aliases recursively.
        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use demo_rt::SystemClock as Real;\n",
                "mod mid {\n",
                "    mod leaf {\n",
                "        use super::super::Real;\n",
                "        pub fn bad() { let _ = Real::new(); }\n",
                "    }\n",
                "}\n",
            ),
        )?;
        let nested_err =
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| "expected super::super::Real import violation to fail".to_owned())?;
        assert!(
            nested_err.contains("crates/demo-core/src/lib.rs")
                && nested_err.contains("demo-rt::SystemClock"),
            "unexpected error: {nested_err}"
        );

        // Nested `use super::super::*;` inherits grandparent bindings across multiple globs.
        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use demo_cli::*;\n",
                "use demo_rt::*;\n",
                "mod mid {\n",
                "    mod leaf {\n",
                "        use super::super::*;\n",
                "        pub fn bad() { let _ = SystemClock::new(); }\n",
                "    }\n",
                "}\n",
            ),
        )?;
        let super_glob_err =
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| "expected super::super::* import violation to fail".to_owned())?;
        assert!(
            super_glob_err.contains("crates/demo-core/src/lib.rs")
                && super_glob_err.contains("demo-rt::SystemClock"),
            "unexpected error: {super_glob_err}"
        );

        Ok(())
    }

    #[test]
    fn forwarding_and_shadowed_macro_rules_fail_closed_with_scoped_safety() -> Result<(), String> {
        let dir = TempDir::new("macro-rules-scoped-safety")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // Forwarding `$item:item` macro MUST fail closed.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub trait ClockPort {}\n",
                "macro_rules! emit { ($item:item) => { $item }; }\n",
                "emit! { pub trait HiddenPort {} }\n",
            ),
        )?;
        let item_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected $item:item forwarding macro to fail closed".to_owned())?;
        assert!(
            item_err.contains("unsupported item macro invocation `emit!`"),
            "unexpected error: {item_err}"
        );

        // Forwarding `$($t:tt)*` macro MUST fail closed.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub trait ClockPort {}\n",
                "macro_rules! emit_tt { ($($t:tt)*) => { $($t)* }; }\n",
                "emit_tt! { pub trait HiddenPort {} }\n",
            ),
        )?;
        let tt_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected $t:tt forwarding macro to fail closed".to_owned())?;
        assert!(
            tt_err.contains("unsupported item macro invocation `emit_tt!`"),
            "unexpected error: {tt_err}"
        );

        // Shadowing an earlier safe macro with an unsafe macro in a child module MUST fail closed.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub trait ClockPort {}\n",
                "macro_rules! m { () => {}; }\n",
                "mod child {\n",
                "    macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
                "    m!();\n",
                "}\n",
            ),
        )?;
        let shadow_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected shadowed unsafe macro in child mod to fail closed".to_owned()
            })?;
        assert!(
            shadow_err.contains("unsupported item macro invocation `m!`"),
            "unexpected error: {shadow_err}"
        );

        // Safe macro in one Cargo target (`src/lib.rs`) MUST NOT leak into another (`src/main.rs`).
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\nmacro_rules! helper { ($ty:ty) => { impl Copy for $ty {} }; }\n",
        )?;
        dir.write("crates/demo-rt/src/main.rs", "helper!(u8);\nfn main() {}\n")?;
        let target_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected safe macro in lib.rs not to leak into main.rs".to_owned())?;
        assert!(
            target_err.contains("unsupported item macro invocation `helper!`"),
            "unexpected error: {target_err}"
        );

        // Safe non-forwarding `$ty:ty` macro invoked in the same scope succeeds.
        dir.write("crates/demo-rt/src/main.rs", "fn main() {}\n")?;
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub trait ClockPort {}\n",
                "trait Marker {}\n",
                "macro_rules! impl_marker { ($($ty:ty),+) => { $(impl Marker for $ty {})+ }; }\n",
                "impl_marker!(u8, u16);\n",
            ),
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        Ok(())
    }

    #[test]
    fn constructor_scan_resolves_type_aliases_in_return_types() -> Result<(), String> {
        let comp = setup_composition_root_fixture("ctor-return-alias")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        comp.write(
            "crates/demo-rt/src/clock.rs",
            concat!(
                "pub trait ClockPort { fn now(&self) -> u64; }\n",
                "#[derive(Clone, Default)]\n",
                "pub struct SystemClock;\n",
                "pub type ClockAlias = SystemClock;\n",
                "pub type ClockResult = Result<ClockAlias, ()>;\n",
                "impl SystemClock {\n",
                "    pub fn new() -> Self { SystemClock }\n",
                "    pub fn build() -> ClockAlias { SystemClock }\n",
                "    pub fn try_build() -> ClockResult { Ok(SystemClock) }\n",
                "    pub fn read_readonly() -> u64 { 0 }\n",
                "}\n",
                "impl ClockPort for SystemClock {\n",
                "    fn now(&self) -> u64 { 0 }\n",
                "}\n",
            ),
        )?;

        for (label, snippet) in [
            (
                "direct return alias constructor",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::build(); }\n",
            ),
            (
                "chained Result return alias constructor",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::try_build(); }\n",
            ),
        ] {
            comp.write("crates/demo-core/src/lib.rs", snippet)?;
            let err =
                super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                    .err()
                    .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
            assert!(
                err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
                "case `{label}` got unexpected error: {err}"
            );
        }

        Ok(())
    }

    #[test]
    fn constructor_scan_classifies_derived_non_constructors_and_unresolved_calls()
    -> Result<(), String> {
        let comp = setup_composition_root_fixture("ctor-derived-traits")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        comp.write(
            "crates/demo-rt/src/clock.rs",
            concat!(
                "pub trait ClockPort { fn now(&self) -> u64; }\n",
                "#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]\n",
                "pub struct SystemClock;\n",
                "impl SystemClock {\n",
                "    pub fn new() -> Self { SystemClock }\n",
                "    pub fn read_readonly() -> u64 { 0 }\n",
                "}\n",
                "impl ClockPort for SystemClock {\n",
                "    fn now(&self) -> u64 { 0 }\n",
                "}\n",
            ),
        )?;

        let info = super::verify_concrete_port_definition_exists(&comp.path, concrete[1])?;
        assert_eq!(info.classify_assoc("new"), super::AssocCallKind::KnownConstructor);
        assert_eq!(info.classify_assoc("default"), super::AssocCallKind::KnownConstructor);
        assert_eq!(info.classify_assoc("eq"), super::AssocCallKind::KnownNonConstructor);
        assert_eq!(info.classify_assoc("clone"), super::AssocCallKind::KnownNonConstructor);
        assert_eq!(info.classify_assoc("cmp"), super::AssocCallKind::KnownNonConstructor);
        assert_eq!(info.classify_assoc("hash"), super::AssocCallKind::KnownNonConstructor);
        assert_eq!(info.classify_assoc("fmt"), super::AssocCallKind::KnownNonConstructor);
        assert_eq!(info.classify_assoc("unknown_ext_ctor"), super::AssocCallKind::Unresolved);

        // Derived trait non-constructing associated calls must NOT false-positive.
        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use core::fmt::{self, Debug};\n",
                "use core::hash::{Hash, Hasher};\n",
                "use demo_rt::SystemClock;\n",
                "pub fn inspect(left: &SystemClock, right: &SystemClock, h: &mut impl Hasher, f: &mut fmt::Formatter<'_>) {\n",
                "    let _ = SystemClock::eq(left, right);\n",
                "    let _ = SystemClock::ne(left, right);\n",
                "    let _ = SystemClock::clone(left);\n",
                "    let _ = SystemClock::cmp(left, right);\n",
                "    let _ = SystemClock::partial_cmp(left, right);\n",
                "    let _ = SystemClock::hash(left, h);\n",
                "    let _ = SystemClock::fmt(left, f);\n",
                "    let _ = <SystemClock as PartialEq>::eq(left, right);\n",
                "    let _ = <SystemClock as Clone>::clone(left);\n",
                "}\n",
            ),
        )?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );

        // Derived `Default::default` and unresolved associated calls still fail closed.
        for (label, snippet) in [
            (
                "derived Default::default",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::default(); }\n",
            ),
            (
                "unresolved associated call",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::unknown_ext_ctor(); }\n",
            ),
        ] {
            comp.write("crates/demo-core/src/lib.rs", snippet)?;
            let err =
                super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                    .err()
                    .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
            assert!(
                err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
                "case `{label}` got unexpected error: {err}"
            );
        }

        Ok(())
    }

    #[test]
    fn cfg_parser_accepts_trailing_comma_in_literal_cfg_predicates() -> Result<(), String> {
        let dir = TempDir::new("cfg-trailing-comma")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        for (label, sim_src) in [
            (
                "literal false with trailing comma",
                "struct Sim;\n#[cfg(false,)]\nimpl demo_rt::ClockPort for Sim {}\n",
            ),
            (
                "cfg(test,) with trailing comma",
                "struct Sim;\n#[cfg(test,)]\nimpl demo_rt::ClockPort for Sim {}\n",
            ),
            (
                "cfg_attr nested cfg(false,) with trailing comma",
                "struct Sim;\n#[cfg_attr(all(), cfg(false,))]\nimpl demo_rt::ClockPort for Sim {}\n",
            ),
        ] {
            dir.write("crates/symbiote-sim/src/lib.rs", sim_src)?;
            let err = super::check_port_parity_with(&dir.path, &manifest)
                .err()
                .ok_or_else(|| format!("expected `{label}` not to satisfy parity"))?;
            assert!(
                err.contains("demo-rt::ClockPort"),
                "case `{label}` got unexpected error: {err}"
            );
        }

        // `#[cfg(true,)]` remains reachable and satisfies parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\n#[cfg(true,)]\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Malformed trailing tokens after the comma are still rejected by `parse_cfg_expr_tokens`.
        let extra_tokens: proc_macro2::TokenStream =
            "false, extra".parse().map_err(|err| format!("failed to lex test tokens: {err}"))?;
        assert_eq!(super::parse_cfg_expr_tokens(extra_tokens), None);

        Ok(())
    }

    #[test]
    fn dpll_budget_exhaustion_returns_indeterminate_and_blocks_sim_parity() -> Result<(), String> {
        // Eight independent `any(aN, bN)` clauses followed by four contradictory `(c, d)` clauses
        // exhaust the 256-split DPLL budget and must return `Indeterminate` (never `Sat`).
        let hard_cfg = concat!(
            "all(",
            "any(a0, b0), any(a1, b1), any(a2, b2), any(a3, b3), ",
            "any(a4, b4), any(a5, b5), any(a6, b6), any(a7, b7), ",
            "any(c, d), any(c, not(d)), any(not(c), d), any(not(c), not(d))",
            ")"
        );
        let tokens: proc_macro2::TokenStream =
            hard_cfg.parse().map_err(|err| format!("failed to lex hard cfg predicate: {err}"))?;
        let parsed = super::parse_cfg_expr_tokens(tokens)
            .ok_or_else(|| "expected hard cfg predicate to parse".to_owned())?;
        assert_eq!(parsed.satisfiability(), super::Satisfiability::Indeterminate);
        assert!(!parsed.is_definitely_satisfiable());
        assert!(parsed.is_possibly_satisfiable());

        let dir = TempDir::new("dpll-indeterminate-parity")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            &format!("struct Sim;\n#[cfg({hard_cfg})]\nimpl demo_rt::ClockPort for Sim {{}}\n"),
        )?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];
        let err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected indeterminate cfg impl not to credit parity".to_owned())?;
        assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

        // A genuinely satisfiable cfg impl still credits simulator parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\n#[cfg(all(feature = \"a\", not(feature = \"b\")))]\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        Ok(())
    }

    #[test]
    fn custom_bin_root_resolves_nested_submodules_without_bin_dir_heuristic() -> Result<(), String>
    {
        let dir = TempDir::new("custom-bin-nested-mod")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write(
            "crates/symbiote-sim/Cargo.toml",
            concat!(
                "[package]\n",
                "name = \"symbiote-sim\"\n",
                "autolib = false\n",
                "autobins = false\n",
                "[[bin]]\n",
                "name = \"tool\"\n",
                "path = \"src/bin/tool.rs\"\n",
            ),
        )?;
        dir.write("crates/symbiote-sim/src/bin/tool.rs", "mod child;\nfn main() {}\n")?;
        dir.write("crates/symbiote-sim/src/bin/child.rs", "mod nested;\n")?;
        // Disconnected `src/bin/nested.rs` must NOT satisfy parity.
        dir.write(
            "crates/symbiote-sim/src/bin/nested.rs",
            "struct Disconnected;\nimpl demo_rt::ClockPort for Disconnected {}\n",
        )?;
        dir.write("crates/symbiote-sim/src/bin/child/nested.rs", "pub struct Empty;\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];
        let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected disconnected src/bin/nested.rs not to satisfy parity".to_owned()
        })?;
        assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

        // Actual `src/bin/child/nested.rs` implementation satisfies parity.
        dir.write(
            "crates/symbiote-sim/src/bin/child/nested.rs",
            "struct RealSim;\nimpl demo_rt::ClockPort for RealSim {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Same nested module resolution applies to composition-root isolation.
        let comp = setup_composition_root_fixture("custom-bin-nested-comp")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];
        comp.write(
            "crates/demo-core/Cargo.toml",
            concat!(
                "[package]\n",
                "name = \"demo-core\"\n",
                "autolib = false\n",
                "autobins = false\n",
                "[[bin]]\n",
                "name = \"tool\"\n",
                "path = \"src/bin/tool.rs\"\n",
            ),
        )?;
        comp.write("crates/demo-core/src/bin/tool.rs", "mod child;\nfn main() {}\n")?;
        comp.write("crates/demo-core/src/bin/child.rs", "mod nested;\n")?;
        comp.write(
            "crates/demo-core/src/bin/nested.rs",
            "pub fn disconnected() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        comp.write("crates/demo-core/src/bin/child/nested.rs", "pub fn clean() {}\n")?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );
        comp.write(
            "crates/demo-core/src/bin/child/nested.rs",
            "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        let comp_err =
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| {
                "expected nested src/bin/child/nested.rs construction to fail".to_owned()
            })?;
        assert!(
            comp_err.contains("crates/demo-core/src/bin/child/nested.rs")
                && comp_err.contains("demo-rt::SystemClock"),
            "unexpected error: {comp_err}"
        );

        Ok(())
    }

    #[test]
    fn included_files_resolve_child_modules_relative_to_included_directory() -> Result<(), String> {
        let dir = TempDir::new("included-mod-base-dir")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "use demo_rt::ClockPort as RealClock;\ninclude!(\"generated/items.inc\");\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/generated/items.inc",
            "#[path = \"leaf.rs\"]\nmod child;\n",
        )?;
        // Wrong `src/leaf.rs` must NOT satisfy parity.
        dir.write(
            "crates/symbiote-sim/src/leaf.rs",
            "struct Wrong;\nimpl super::RealClock for Wrong {}\n",
        )?;
        dir.write("crates/symbiote-sim/src/generated/leaf.rs", "pub struct Empty;\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];
        let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected src/leaf.rs not to satisfy parity for included #[path] mod".to_owned()
        })?;
        assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

        // Actual `src/generated/leaf.rs` shares enclosing lexical scope (`super::RealClock`)
        // and satisfies parity.
        dir.write(
            "crates/symbiote-sim/src/generated/leaf.rs",
            "struct Right;\nimpl super::RealClock for Right {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Same rule applies to composition-root isolation for included `#[path]` and plain `mod`.
        let comp = setup_composition_root_fixture("included-mod-base-dir-comp")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];
        comp.write(
            "crates/demo-core/src/lib.rs",
            "use demo_rt::SystemClock as Real;\ninclude!(\"generated/items.inc\");\n",
        )?;
        comp.write(
            "crates/demo-core/src/generated/items.inc",
            "#[path = \"leaf.rs\"]\nmod child;\n",
        )?;
        comp.write(
            "crates/demo-core/src/leaf.rs",
            "pub fn wrong() { let _ = super::Real::new(); }\n",
        )?;
        comp.write("crates/demo-core/src/generated/leaf.rs", "pub fn clean() {}\n")?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );
        comp.write(
            "crates/demo-core/src/generated/leaf.rs",
            "pub fn bad() { let _ = super::Real::new(); }\n",
        )?;
        let comp_err =
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| {
                "expected src/generated/leaf.rs construction to fail isolation".to_owned()
            })?;
        assert!(
            comp_err.contains("crates/demo-core/src/generated/leaf.rs")
                && comp_err.contains("demo-rt::SystemClock"),
            "unexpected error: {comp_err}"
        );

        // Plain `mod plain;` inside an included file also resolves relative to `src/generated/`.
        comp.write("crates/demo-core/src/generated/items.inc", "mod plain;\n")?;
        comp.write(
            "crates/demo-core/src/generated/plain.rs",
            "pub fn bad() { let _ = super::Real::new(); }\n",
        )?;
        let plain_err =
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                .err()
                .ok_or_else(|| {
                "expected src/generated/plain.rs construction to fail isolation".to_owned()
            })?;
        assert!(
            plain_err.contains("crates/demo-core/src/generated/plain.rs")
                && plain_err.contains("demo-rt::SystemClock"),
            "unexpected error: {plain_err}"
        );

        Ok(())
    }

    #[test]
    fn function_local_super_imports_preserve_enclosing_module_ancestry() -> Result<(), String> {
        let comp = setup_composition_root_fixture("fn-local-super-ancestry")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        for (label, snippet) in [
            (
                "function-local use super::SystemClock",
                concat!(
                    "use demo_cli::*;\n",
                    "use demo_rt::*;\n",
                    "mod child {\n",
                    "    pub fn bad() {\n",
                    "        use super::SystemClock;\n",
                    "        let _ = SystemClock::new();\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "function-local use super::super::*",
                concat!(
                    "use demo_cli::*;\n",
                    "use demo_rt::*;\n",
                    "mod mid {\n",
                    "    mod leaf {\n",
                    "        pub fn bad() {\n",
                    "            use super::super::*;\n",
                    "            let _ = SystemClock::new();\n",
                    "        }\n",
                    "    }\n",
                    "}\n",
                ),
            ),
            (
                "nested block use super::SystemClock",
                concat!(
                    "use demo_cli::*;\n",
                    "use demo_rt::*;\n",
                    "mod child {\n",
                    "    pub fn bad() {\n",
                    "        {\n",
                    "            use super::SystemClock;\n",
                    "            let _ = SystemClock::new();\n",
                    "        }\n",
                    "    }\n",
                    "}\n",
                ),
            ),
        ] {
            comp.write("crates/demo-core/src/lib.rs", snippet)?;
            let err =
                super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                    .err()
                    .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
            assert!(
                err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
                "case `{label}` got unexpected error: {err}"
            );
        }

        Ok(())
    }

    #[test]
    fn self_qualified_included_local_module_cannot_masquerade_as_external_crate()
    -> Result<(), String> {
        let dir = TempDir::new("self-local-mod-shadow")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write(
            "crates/symbiote-sim/src/local_mod.inc",
            "mod demo_rt {\n    pub(super) trait ClockPort {}\n}\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "include!(\"local_mod.inc\");\n",
                "use self::demo_rt::ClockPort;\n",
                "struct Sim;\n",
                "impl ClockPort for Sim {}\n",
            ),
        )?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];
        let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected included local mod demo_rt via self:: not to satisfy parity".to_owned()
        })?;
        assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

        // Direct `impl self::demo_rt::ClockPort for Sim {}` also must not masquerade as external.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "include!(\"local_mod.inc\");\n",
                "struct Sim;\n",
                "impl self::demo_rt::ClockPort for Sim {}\n",
            ),
        )?;
        let direct_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected direct self::demo_rt::ClockPort not to satisfy parity".to_owned()
            })?;
        assert!(direct_err.contains("demo-rt::ClockPort"), "unexpected error: {direct_err}");

        // Explicit leading-colon `use ::demo_rt::ClockPort;` bypasses local `mod demo_rt`.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "include!(\"local_mod.inc\");\n",
                "use ::demo_rt::ClockPort;\n",
                "struct Sim;\n",
                "impl ClockPort for Sim {}\n",
            ),
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Legitimate `use demo_rt as rt; use self::rt::ClockPort;` still resolves to `demo_rt`.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "use demo_rt as rt;\n",
                "use self::rt::ClockPort;\n",
                "struct Sim;\n",
                "impl ClockPort for Sim {}\n",
            ),
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        Ok(())
    }

    #[test]
    fn conditional_include_imports_do_not_leak_across_contradictory_cfgs() -> Result<(), String> {
        let dir = TempDir::new("cond-include-import-cfg")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write("crates/symbiote-sim/src/imports.inc", "use demo_rt::ClockPort as Bound;\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "#[cfg(feature = \"x\")]\n",
                "include!(\"imports.inc\");\n",
                "#[cfg(not(feature = \"x\"))]\n",
                "trait Bound {}\n",
                "struct Sim;\n",
                "#[cfg(not(feature = \"x\"))]\n",
                "impl Bound for Sim {}\n",
            ),
        )?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];
        let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected conditional include import not to leak into contradictory cfg impl".to_owned()
        })?;
        assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

        // Direct conditional `use` also must not leak into contradictory `#[cfg(not(...))]` impl.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "#[cfg(feature = \"x\")]\n",
                "use demo_rt::ClockPort as Bound;\n",
                "#[cfg(not(feature = \"x\"))]\n",
                "trait Bound {}\n",
                "struct Sim;\n",
                "#[cfg(not(feature = \"x\"))]\n",
                "impl Bound for Sim {}\n",
            ),
        )?;
        let direct_err =
            super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
                "expected conditional use import not to leak into contradictory cfg impl".to_owned()
            })?;
        assert!(direct_err.contains("demo-rt::ClockPort"), "unexpected error: {direct_err}");

        // Matching `#[cfg(feature = "x")]` on both include and impl satisfies parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            concat!(
                "#[cfg(feature = \"x\")]\n",
                "include!(\"imports.inc\");\n",
                "#[cfg(not(feature = \"x\"))]\n",
                "trait Bound {}\n",
                "struct Sim;\n",
                "#[cfg(feature = \"x\")]\n",
                "impl Bound for Sim {}\n",
            ),
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        Ok(())
    }

    #[test]
    fn import_candidate_retention_does_not_truncate_at_64_and_fails_closed_on_overflow()
    -> Result<(), String> {
        let comp = setup_composition_root_fixture("many-glob-candidates")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        // 63 unrelated globs followed by `demo_rt::*` puts `demo_rt::clock::SystemClock`
        // at candidate slot #65 (after raw `clock::SystemClock`), which must still be caught.
        let mut src = String::new();
        for idx in 0..63 {
            use std::fmt::Write as _;
            let _ = writeln!(src, "use unrelated_{idx}::*;");
        }
        src.push_str("use demo_rt::*;\n");
        src.push_str("type ClockAlias = clock::SystemClock;\n");
        src.push_str("pub fn bad() { let _ = ClockAlias::new(); }\n");
        comp.write("crates/demo-core/src/lib.rs", &src)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected candidate #65 after 63 unrelated globs to fail".to_owned())?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "unexpected error: {err}"
        );

        // Overflowing the bounded candidate collector returns an explicit fail-closed diagnostic.
        let mut resolved = Vec::new();
        super::push_unique_resolved_bounded(
            &mut resolved,
            vec!["a".to_owned()],
            super::CfgExpr::True,
            1,
        )?;
        let overflow_err = super::push_unique_resolved_bounded(
            &mut resolved,
            vec!["b".to_owned()],
            super::CfgExpr::True,
            1,
        )
        .err()
        .ok_or_else(|| "expected bounded candidate overflow to return error".to_owned())?;
        assert!(
            overflow_err.contains("incomplete import resolution"),
            "unexpected overflow error: {overflow_err}"
        );

        let mut targets = Vec::new();
        super::push_unique_target_bounded(
            &mut targets,
            super::ImportTarget {
                path: vec!["a".to_owned()],
                absolute: false,
                cfg: super::CfgExpr::True,
            },
            1,
        )?;
        let target_overflow_err = super::push_unique_target_bounded(
            &mut targets,
            super::ImportTarget {
                path: vec!["b".to_owned()],
                absolute: false,
                cfg: super::CfgExpr::True,
            },
            1,
        )
        .err()
        .ok_or_else(|| "expected bounded target overflow to return error".to_owned())?;
        assert!(
            target_overflow_err.contains("incomplete import resolution"),
            "unexpected target overflow error: {target_overflow_err}"
        );

        Ok(())
    }

    #[test]
    fn reexport_fixpoint_resolves_independently_of_module_alphabetical_order() -> Result<(), String>
    {
        let dir = TempDir::new("reexport-order-independent")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // `a` precedes `z` alphabetically in `BTreeMap`, yet `a` explicitly reexports from `z`,
        // which reexports from `inner`, and root globs `a::*`.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "mod inner { pub trait ClockPort {} }\n",
                "pub mod z { pub use crate::inner::ClockPort; }\n",
                "pub mod a { pub use crate::z::ClockPort; }\n",
                "pub use a::*;\n",
            ),
        )?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        // Genuine ambiguity between two distinct glob reexports still fails closed.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub mod v2 { pub trait ClockPort {} }\n",
                "pub mod v3 { pub use std::cmp::Eq as ClockPort; }\n",
                "pub use v2::*;\n",
                "pub use v3::*;\n",
            ),
        )?;
        let ambig_err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| "expected ambiguous glob reexport at root to fail parity".to_owned())?;
        assert!(ambig_err.contains("demo-rt::ClockPort"), "unexpected error: {ambig_err}");

        Ok(())
    }

    #[test]
    fn speculative_glob_candidates_validate_intermediate_module_paths() -> Result<(), String> {
        let comp = setup_composition_root_fixture("speculative-glob-intermediate")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        // `demo_rt::other_crate::SystemClock` does NOT exist in `demo_rt`, so speculative glob
        // expansion must not produce a false positive for `other_crate::SystemClock`.
        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use demo_rt::*;\n",
                "type A = other_crate::SystemClock;\n",
                "pub fn ok() { let _ = A::new(); }\n",
            ),
        )?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );

        // Real `demo_rt::clock::SystemClock` via `use demo_rt::*;` still fails isolation.
        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use demo_rt::*;\n",
                "type A = clock::SystemClock;\n",
                "pub fn bad() { let _ = A::new(); }\n",
            ),
        )?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| {
                "expected valid demo_rt::clock::SystemClock glob path to fail".to_owned()
            })?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "unexpected error: {err}"
        );

        Ok(())
    }

    #[test]
    fn forwarded_ident_metavariables_in_macro_rules_fail_closed() -> Result<(), String> {
        let dir = TempDir::new("macro-rules-ident-forward")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        for (label, lib_src, macro_name) in [
            (
                "forwarded ident emitting pub trait",
                concat!(
                    "pub trait ClockPort {}\n",
                    "macro_rules! emit { ($kw:ident) => { pub $kw HiddenPort {} }; }\n",
                    "emit!(trait);\n",
                ),
                "emit!",
            ),
            (
                "forwarded ident emitting mod",
                concat!(
                    "pub trait ClockPort {}\n",
                    "macro_rules! emit_mod { ($kw:ident) => { $kw hidden; }; }\n",
                    "emit_mod!(mod);\n",
                ),
                "emit_mod!",
            ),
        ] {
            dir.write("crates/demo-rt/src/lib.rs", lib_src)?;
            let err = super::check_port_parity_with(&dir.path, &manifest)
                .err()
                .ok_or_else(|| format!("expected `{label}` to fail closed"))?;
            assert!(
                err.contains(&format!("unsupported item macro invocation `{macro_name}`")),
                "case `{label}` got unexpected error: {err}"
            );
        }

        Ok(())
    }

    #[test]
    fn conditional_macro_rules_definitions_combine_safety_across_cfg_branches() -> Result<(), String>
    {
        let dir = TempDir::new("macro-rules-cfg-branches")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
        let manifest = [super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        }];

        // Trait-emitting macro under `cfg(feature = "x")` followed by harmless definition under
        // `cfg(not(feature = "x"))` MUST fail closed on unconditional `m!()`.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub trait ClockPort {}\n",
                "#[cfg(feature = \"x\")]\n",
                "macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
                "#[cfg(not(feature = \"x\"))]\n",
                "macro_rules! m { () => {}; }\n",
                "m!();\n",
            ),
        )?;
        let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected conditional unsafe macro followed by safe complement to fail closed"
                .to_owned()
        })?;
        assert!(err.contains("unsupported item macro invocation `m!`"), "unexpected error: {err}");

        // Invoking `m!()` exclusively under the safe `cfg(not(feature = "x"))` branch succeeds.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub trait ClockPort {}\n",
                "#[cfg(feature = \"x\")]\n",
                "macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
                "#[cfg(not(feature = \"x\"))]\n",
                "macro_rules! m { () => {}; }\n",
                "#[cfg(not(feature = \"x\"))]\n",
                "m!();\n",
            ),
        )?;
        assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

        Ok(())
    }

    #[test]
    fn constructor_scan_resolves_namespace_qualified_return_type_aliases() -> Result<(), String> {
        let comp = setup_composition_root_fixture("ctor-ns-return-alias")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        comp.write(
            "crates/demo-rt/src/clock.rs",
            concat!(
                "pub trait ClockPort { fn now(&self) -> u64; }\n",
                "#[derive(Clone, Default)]\n",
                "pub struct SystemClock;\n",
                "mod aliases {\n",
                "    pub type Clock = super::SystemClock;\n",
                "    pub type ClockResult = Result<Clock, ()>;\n",
                "}\n",
                "mod other {\n",
                "    pub type Clock = u64;\n",
                "}\n",
                "impl SystemClock {\n",
                "    pub fn new() -> Self { SystemClock }\n",
                "    pub fn build() -> aliases::Clock { SystemClock }\n",
                "    pub fn try_build() -> aliases::ClockResult { Ok(SystemClock) }\n",
                "    pub fn read_other() -> other::Clock { 0 }\n",
                "}\n",
                "impl ClockPort for SystemClock {\n",
                "    fn now(&self) -> u64 { 0 }\n",
                "}\n",
            ),
        )?;

        let info = super::verify_concrete_port_definition_exists(&comp.path, concrete[1])?;
        assert_eq!(info.classify_assoc("build"), super::AssocCallKind::KnownConstructor);
        assert_eq!(info.classify_assoc("try_build"), super::AssocCallKind::KnownConstructor);
        assert_eq!(info.classify_assoc("read_other"), super::AssocCallKind::KnownNonConstructor);

        // Calling `read_other` (returning `other::Clock = u64`) is NOT a constructor violation.
        comp.write(
            "crates/demo-core/src/lib.rs",
            "use demo_rt::SystemClock;\npub fn ok() { let _ = SystemClock::read_other(); }\n",
        )?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );

        // Calling `build` or `try_build` (returning `aliases::Clock` / `aliases::ClockResult`) fails.
        for (label, snippet) in [
            (
                "namespace-qualified return alias",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::build(); }\n",
            ),
            (
                "chained namespace-qualified Result alias",
                "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::try_build(); }\n",
            ),
        ] {
            comp.write("crates/demo-core/src/lib.rs", snippet)?;
            let err =
                super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                    .err()
                    .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
            assert!(
                err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
                "case `{label}` got unexpected error: {err}"
            );
        }

        Ok(())
    }

    #[test]
    fn trait_alias_cannot_suppress_known_constructor_in_qualified_call() -> Result<(), String> {
        let comp = setup_composition_root_fixture("trait-alias-qualified-ctor")?;
        let concrete = [
            super::ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "StdProcessRunner",
                defining_file: "crates/demo-cli/src/runner.rs",
            },
            super::ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
            },
        ];
        let allowlist = [super::CompositionRootAllowance {
            rel_file: "apps/demo-app/src/lib.rs",
            allowed_ports: &["StdProcessRunner", "SystemClock"],
        }];

        // Aliasing `core::default::Default as Debug` MUST NOT suppress `<SystemClock as Debug>::default()`.
        for (label, snippet) in [
            (
                "Default aliased as Debug",
                concat!(
                    "use core::default::Default as Debug;\n",
                    "use demo_rt::SystemClock;\n",
                    "pub fn bad() { let _ = <SystemClock as Debug>::default(); }\n",
                ),
            ),
            (
                "custom factory trait aliased as PartialEq",
                concat!(
                    "use demo_rt::SystemClock;\n",
                    "trait Factory { fn make() -> SystemClock; }\n",
                    "use self::Factory as PartialEq;\n",
                    "pub fn bad() { let _ = <SystemClock as PartialEq>::make(); }\n",
                ),
            ),
            (
                "local shadowed Debug trait with unknown constructor method",
                concat!(
                    "use demo_rt::SystemClock;\n",
                    "trait Debug { fn make() -> SystemClock; }\n",
                    "pub fn bad() { let _ = <SystemClock as Debug>::make(); }\n",
                ),
            ),
        ] {
            comp.write("crates/demo-core/src/lib.rs", snippet)?;
            let err =
                super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
                    .err()
                    .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
            assert!(
                err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
                "case `{label}` got unexpected error: {err}"
            );
        }

        // Legitimate aliased `core::fmt::Debug as Dbg` calling verified `fmt` stays allowed.
        comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use core::fmt::{self, Debug as Dbg};\n",
                "use demo_rt::SystemClock;\n",
                "pub fn ok(clock: &SystemClock, f: &mut fmt::Formatter<'_>) {\n",
                "    let _ = <SystemClock as Dbg>::fmt(clock, f);\n",
                "}\n",
            ),
        )?;
        assert_eq!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
            Ok(())
        );

        Ok(())
    }

    #[test]
    fn xtask_command_doc_parity_validates_commands_and_planned_annotations() -> Result<(), String> {
        let dir = TempDir::new("xtask-cmd-doc-parity")?;

        // Valid commands, placeholders, bare router mentions, flags, and planned annotations pass.
        dir.write(
            "AGENTS.md",
            concat!(
                "Run `cargo xtask <cmd>` or `cargo xtask` directly.\n",
                "- Active: `cargo xtask check`, `cargo xtask verify`, `cargo xtask primitive-audit --strict`.\n",
                "- Planned: `cargo xtask dst-mutants` — planned (`T-DST-DIFF-MUTANTS`); ",
                "`cargo xtask dst` — planned (`T-DST-GEN-AND-ORACLE-HARDENING`).\n",
            ),
        )?;
        dir.write(
            "docs/guide.md",
            concat!(
                "Run `cargo xtask coverage --report-only` or wrapped planned\n",
                "`cargo xtask future-sweep`\n",
                "(planned (`T-FUTURE`)).\n",
                "```bash\n",
                "cargo xtask rti\n",
                "```\n",
            ),
        )?;
        dir.write("spec/PREFERENCES.md", "Check with `cargo xtask verus`.\n")?;
        dir.write("skills/symbiote-test/SKILL.md", "Run `cargo xtask ci`.\n")?;
        assert_eq!(super::check_xtask_command_doc_parity(&dir.path), Ok(()));

        // Unannotated unimplemented command in AGENTS.md fails.
        dir.write("AGENTS.md", "Run `cargo xtask mutants` locally.\n")?;
        let agents_err = super::check_xtask_command_doc_parity(&dir.path);
        assert!(
            agents_err
                .as_ref()
                .is_err_and(|m| m.contains("cargo xtask mutants") && m.contains("AGENTS.md")),
            "expected AGENTS.md rejection, got: {agents_err:?}"
        );
        dir.write("AGENTS.md", "Run `cargo xtask check`.\n")?;

        // Separate sentence with planned() does NOT excuse an unannotated second sentence.
        dir.write(
            "docs/guide.md",
            "Use `cargo xtask dst` (planned (`T-DST`)). Also run `cargo xtask bogus`.\n",
        )?;
        let sentence_err = super::check_xtask_command_doc_parity(&dir.path);
        assert!(
            sentence_err
                .as_ref()
                .is_err_and(|m| m.contains("cargo xtask bogus") && m.contains("guide.md")),
            "expected separate-sentence rejection, got: {sentence_err:?}"
        );

        // Empty planned () does NOT excuse an unimplemented command.
        dir.write("docs/guide.md", "Use `cargo xtask bogus` (planned ()).\n")?;
        let empty_planned = super::check_xtask_command_doc_parity(&dir.path);
        assert!(
            empty_planned.as_ref().is_err_and(|m| m.contains("cargo xtask bogus")),
            "expected empty planned() rejection, got: {empty_planned:?}"
        );

        // Unknown command inside fenced code block fails.
        dir.write("docs/guide.md", "```bash\ncargo xtask fuzz\n```\n")?;
        let fence_err = super::check_xtask_command_doc_parity(&dir.path);
        assert!(
            fence_err
                .as_ref()
                .is_err_and(|m| m.contains("cargo xtask fuzz") && m.contains("fenced")),
            "expected fenced block rejection, got: {fence_err:?}"
        );
        dir.write("docs/guide.md", "Run `cargo xtask verify`.\n")?;

        // Unknown command in spec/ and skills/ fails.
        dir.write("spec/PREFERENCES.md", "Enforce via `cargo xtask ghost-check`.\n")?;
        let spec_err = super::check_xtask_command_doc_parity(&dir.path);
        assert!(spec_err.as_ref().is_err_and(|m| m.contains("cargo xtask ghost-check")));
        dir.write("spec/PREFERENCES.md", "Enforce via `cargo xtask verify`.\n")?;

        dir.write("skills/symbiote-test/SKILL.md", "Run `cargo xtask phantom`.\n")?;
        let skill_err = super::check_xtask_command_doc_parity(&dir.path);
        assert!(skill_err.as_ref().is_err_and(|m| m.contains("cargo xtask phantom")));

        Ok(())
    }

    fn init_temp_git_repo(dir: &Path) -> Result<String, String> {
        for args in [
            vec!["init", "--quiet"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test User"],
            vec!["commit", "--allow-empty", "--quiet", "-m", "Initial commit"],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(&args)
                .status()
                .map_err(|err| format!("failed to run git {args:?}: {err}"))?;
            if !status.success() {
                return Err(format!("git {args:?} failed with {status}"));
            }
        }
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .map_err(|err| format!("failed to resolve HEAD: {err}"))?;
        if !output.status.success() {
            return Err(format!("git rev-parse HEAD failed with {}", output.status));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    #[test]
    fn plan_yaml_provenance_enforces_evidence_and_duplicate_task_ids() -> Result<(), String> {
        let dir = TempDir::new("plan-provenance-ev")?;
        let head_oid = init_temp_git_repo(&dir.path)?;
        let broken_oid = "0ff7b1d452f00000000000000000000000000000";

        // Positive fixture: valid commit OID + evidence / evidence_waived + decision record + allowlisted legacy debt.
        dir.write(
            "plan.yaml",
            &format!(
                concat!(
                    "tasks:\n",
                    "- id: T-OK-EVIDENCE\n",
                    "  status: completed\n",
                    "  git_head_revision: {head_oid}\n",
                    "  evidence: 'HEAD {head_oid}: cargo xtask ci PASS'\n",
                    "- id: T-OK-WAIVED\n",
                    "  status: completed\n",
                    "  git_head_revision: {head_oid}\n",
                    "  evidence_waived: 'docs-only migration'\n",
                    "- id: T-OK-DECISION\n",
                    "  status: completed\n",
                    "  decision:\n",
                    "    answer: 'Keep single leaf crate'\n",
                    "    decision_maker: 'Dan Kubb'\n",
                    "    evidence: 'Recorded in triage'\n",
                    "- id: T-LEGACY-DEBT\n",
                    "  status: completed\n",
                    "  git_head_revision: {broken_oid}\n",
                    "- id: T-PENDING\n",
                    "  status: pending\n",
                ),
                head_oid = head_oid,
                broken_oid = broken_oid,
            ),
        )?;
        assert_eq!(
            super::check_plan_yaml_provenance_with(
                &dir.path,
                &["T-LEGACY-DEBT"],
                &["T-LEGACY-DEBT"],
            ),
            Ok(())
        );

        // Negative: decision task missing decision.evidence fails.
        dir.write(
            "plan.yaml",
            concat!(
                "tasks:\n",
                "- id: T-BAD-DECISION\n",
                "  status: completed\n",
                "  decision:\n",
                "    answer: 'Keep'\n",
                "    decision_maker: 'Dan Kubb'\n",
            ),
        )?;
        let bad_decision = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
        assert!(bad_decision.as_ref().is_err_and(|m| m.contains("T-BAD-DECISION")));

        // Negative: decision task carrying a bogus git_head_revision still fails OID validation.
        dir.write(
            "plan.yaml",
            &format!(
                concat!(
                    "tasks:\n",
                    "- id: T-BAD-DECISION-OID\n",
                    "  status: completed\n",
                    "  git_head_revision: {broken_oid}\n",
                    "  decision:\n",
                    "    answer: 'Keep'\n",
                    "    decision_maker: 'Dan Kubb'\n",
                    "    evidence: 'Recorded'\n",
                ),
                broken_oid = broken_oid,
            ),
        )?;
        let bad_decision_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
        assert!(bad_decision_oid.as_ref().is_err_and(|m| m.contains("T-BAD-DECISION-OID")));

        // Negative: new completed task missing both evidence and evidence_waived fails.
        dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-NO-EV\n  status: completed\n  git_head_revision: {head_oid}\n"
            ),
        )?;
        let no_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
        assert!(no_ev.as_ref().is_err_and(|m| m.contains("T-NO-EV") && m.contains("evidence:")));

        // Negative: whitespace-only evidence fails.
        dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-EMPTY-EV\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: '   '\n"
            ),
        )?;
        let empty_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
        assert!(empty_ev.as_ref().is_err_and(|m| m.contains("T-EMPTY-EV")));

        // Negative: duplicate task ID fails.
        dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-DUP\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: 'ok'\n- id: T-DUP\n  status: pending\n"
            ),
        )?;
        let dup = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
        assert!(dup.as_ref().is_err_and(|m| m.contains("duplicate task `id` `T-DUP`")));

        Ok(())
    }

    #[test]
    fn plan_yaml_provenance_enforces_oid_resolution_and_shrinking_allowlists() -> Result<(), String>
    {
        let dir = TempDir::new("plan-provenance-oid")?;
        let head_oid = init_temp_git_repo(&dir.path)?;
        let broken_oid = "0ff7b1d452f00000000000000000000000000000";

        // Negative: missing git_head_revision fails.
        dir.write("plan.yaml", "tasks:\n- id: T-NO-OID\n  status: completed\n  evidence: 'ok'\n")?;
        let no_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
        assert!(
            no_oid
                .as_ref()
                .is_err_and(|m| m.contains("T-NO-OID") && m.contains("missing `git_head_revision`"))
        );

        // Negative: non-hex ref name fails.
        dir.write(
            "plan.yaml",
            "tasks:\n- id: T-REF-OID\n  status: completed\n  git_head_revision: main\n  evidence: 'ok'\n",
        )?;
        let ref_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
        assert!(
            ref_oid
                .as_ref()
                .is_err_and(|m| m.contains("T-REF-OID") && m.contains("invalid OID syntax"))
        );

        // Negative: unresolvable 40-hex commit OID not in allowlist fails.
        dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-BAD-OID\n  status: completed\n  git_head_revision: {broken_oid}\n  evidence: 'ok'\n"
            ),
        )?;
        let bad_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
        assert!(
            bad_oid
                .as_ref()
                .is_err_and(|m| m.contains("T-BAD-OID") && m.contains("unresolvable commit OID"))
        );

        // Negative: stale broken-OID and missing-evidence allowlist entries fail.
        dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-REPAIRED\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: 'ok'\n"
            ),
        )?;
        let stale_oid = super::check_plan_yaml_provenance_with(&dir.path, &["T-REPAIRED"], &[]);
        assert!(stale_oid.as_ref().is_err_and(|m| m.contains("stale PLAN_BROKEN_OID_ALLOWLIST")));

        let stale_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &["T-REPAIRED"]);
        assert!(
            stale_ev.as_ref().is_err_and(|m| m.contains("stale PLAN_MISSING_EVIDENCE_ALLOWLIST"))
        );

        Ok(())
    }

    #[test]
    fn architecture_doc_parity_checks_workspace_crates_and_trait_manifest() -> Result<(), String> {
        let dir = TempDir::new("arch-doc-parity")?;
        dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n")?;
        dir.write("crates/symbiote-core/Cargo.toml", "[package]\nname = \"symbiote-core\"\n")?;
        dir.write("crates/symbiote-rt/Cargo.toml", "[package]\nname = \"symbiote-rt\"\n")?;
        dir.write("apps/symbiote/Cargo.toml", "[package]\nname = \"symbiote\"\n")?;

        let manifest = [
            super::PublicTraitManifestEntry {
                crate_name: "symbiote-core",
                trait_name: "CoreTrait",
                kind: super::PublicTraitKind::DomainTrait,
            },
            super::PublicTraitManifestEntry {
                crate_name: "symbiote-rt",
                trait_name: "RtPort",
                kind: super::PublicTraitKind::Port,
            },
        ];

        let valid_doc = "\
# Architecture

Crates: `symbiote-core`, `symbiote-rt`, `symbiote`.

| Crate | Trait | Kind | Role |
| --- | --- | --- | --- |
| `symbiote-core` | `CoreTrait` | `DomainTrait` | Core abstraction. |
| `symbiote-rt` | `RtPort` | `Port` | Runtime seam. |
";
        dir.write("docs/architecture.md", valid_doc)?;
        assert_eq!(super::check_architecture_doc_parity_with(&dir.path, &manifest), Ok(()));

        // Missing workspace package fails.
        dir.write("docs/architecture.md", valid_doc.replace(", `symbiote`", "").as_str())?;
        let missing_pkg = super::check_architecture_doc_parity_with(&dir.path, &manifest)
            .err()
            .ok_or("expected missing package error")?;
        assert!(missing_pkg.contains("`symbiote`"), "unexpected error: {missing_pkg}");

        // Stale `symbiote-*` crate name fails.
        dir.write("docs/architecture.md", &format!("{valid_doc}\nMention `symbiote-ghost`.\n"))?;
        let stale_pkg = super::check_architecture_doc_parity_with(&dir.path, &manifest)
            .err()
            .ok_or("expected stale package error")?;
        assert!(stale_pkg.contains("`symbiote-ghost`"), "unexpected error: {stale_pkg}");

        // Missing trait entry fails.
        dir.write(
            "docs/architecture.md",
            "\
# Architecture
Crates: `symbiote-core`, `symbiote-rt`, `symbiote`.
| Crate | Trait | Kind | Role |
| --- | --- | --- | --- |
| `symbiote-core` | `CoreTrait` | `DomainTrait` | Core abstraction. |
",
        )?;
        let missing_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
            .err()
            .ok_or("expected missing trait error")?;
        assert!(missing_trait.contains("RtPort"), "unexpected error: {missing_trait}");

        // Wrong trait Kind fails.
        dir.write(
            "docs/architecture.md",
            valid_doc.replace("| `RtPort` | `Port` |", "| `RtPort` | `DomainTrait` |").as_str(),
        )?;
        let wrong_kind = super::check_architecture_doc_parity_with(&dir.path, &manifest)
            .err()
            .ok_or("expected wrong kind error")?;
        assert!(wrong_kind.contains("RtPort"), "unexpected error: {wrong_kind}");

        // Stale extra trait entry fails.
        dir.write(
            "docs/architecture.md",
            &format!("{valid_doc}| `symbiote-rt` | `OldPort` | `Port` | Removed. |\n"),
        )?;
        let stale_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
            .err()
            .ok_or("expected stale trait error")?;
        assert!(stale_trait.contains("OldPort"), "unexpected error: {stale_trait}");

        // Duplicate trait row fails.
        dir.write(
            "docs/architecture.md",
            &format!("{valid_doc}| `symbiote-rt` | `RtPort` | `Port` | Duplicate. |\n"),
        )?;
        let dup_trait = super::check_architecture_doc_parity_with(&dir.path, &manifest)
            .err()
            .ok_or("expected duplicate trait error")?;
        assert!(dup_trait.contains("duplicate"), "unexpected error: {dup_trait}");

        // Missing inventory table header fails.
        dir.write(
            "docs/architecture.md",
            "# Architecture\nCrates: `symbiote-core`, `symbiote-rt`, `symbiote`.\n",
        )?;
        assert!(super::check_architecture_doc_parity_with(&dir.path, &manifest).is_err());

        Ok(())
    }

    #[test]
    fn crate_tier_dependency_check_enforces_direction_metadata_and_shrinking_allowlist()
    -> Result<(), String> {
        let dir = TempDir::new("crate-tier-deps")?;
        dir.write(
            "Cargo.toml",
            "\
[workspace]
members = [\"crates/*\", \"apps/*\"]

[workspace.dependencies]
symbiote-rt = { path = \"crates/symbiote-rt\" }
",
        )?;
        dir.write(
            "crates/symbiote-t0/Cargo.toml",
            "[package]\nname = \"symbiote-t0\"\n[package.metadata.symbiote]\ntier = 0\n",
        )?;
        dir.write(
            "crates/symbiote-t1a/Cargo.toml",
            "\
[package]
name = \"symbiote-t1a\"
[package.metadata.symbiote]
tier = 1
[dependencies]
symbiote-t0 = { path = \"../symbiote-t0\" }
",
        )?;
        dir.write(
            "crates/symbiote-t1b/Cargo.toml",
            "\
[package]
name = \"symbiote-t1b\"
[package.metadata.symbiote]
tier = 1
[dependencies]
symbiote-t1a = { path = \"../symbiote-t1a\" }
",
        )?;
        dir.write(
            "crates/symbiote-rt/Cargo.toml",
            "\
[package]
name = \"symbiote-rt\"
[package.metadata.symbiote]
tier = 2
[dependencies]
symbiote-t1b = { path = \"../symbiote-t1b\" }
",
        )?;
        dir.write(
            "crates/symbiote-a1/Cargo.toml",
            "\
[package]
name = \"symbiote-a1\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
",
        )?;
        dir.write(
            "crates/symbiote-a2/Cargo.toml",
            "\
[package]
name = \"symbiote-a2\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
symbiote-a1 = { path = \"../symbiote-a1\" }
",
        )?;
        dir.write(
            "apps/symbiote/Cargo.toml",
            "\
[package]
name = \"symbiote\"
[package.metadata.symbiote]
tier = 5
[dependencies]
symbiote-a2 = { path = \"../../crates/symbiote-a2\" }
",
        )?;

        let design = [("symbiote-t1b", "symbiote-t1a")];
        let debt = [("symbiote-a2", "symbiote-a1")];
        assert_eq!(super::check_crate_tier_dependencies_with(&dir.path, &design, &debt), Ok(()));

        // Unlisted lateral dependency fails.
        let lateral_err = super::check_crate_tier_dependencies_with(&dir.path, &design, &[])
            .err()
            .ok_or("expected forbidden lateral dependency error")?;
        assert!(
            lateral_err.contains("symbiote-a2") && lateral_err.contains("symbiote-a1"),
            "unexpected error: {lateral_err}"
        );

        // Stale debt allowlist entry fails once lateral edge is removed.
        dir.write(
            "crates/symbiote-a2/Cargo.toml",
            "\
[package]
name = \"symbiote-a2\"
[package.metadata.symbiote]
tier = 3
[dependencies]
symbiote-rt = { workspace = true }
",
        )?;
        let stale_debt = super::check_crate_tier_dependencies_with(&dir.path, &design, &debt)
            .err()
            .ok_or("expected stale debt allowlist error")?;
        assert!(stale_debt.contains("stale"), "unexpected error: {stale_debt}");
        assert_eq!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]), Ok(()));

        // Upward dependency via target-specific workspace-inherited dep fails.
        dir.write(
            "crates/symbiote-t1a/Cargo.toml",
            "\
[package]
name = \"symbiote-t1a\"
[package.metadata.symbiote]
tier = 1
[target.'cfg(unix)'.dependencies]
rt_alias = { package = \"symbiote-rt\", path = \"../symbiote-rt\" }
",
        )?;
        let upward_err = super::check_crate_tier_dependencies_with(&dir.path, &design, &[])
            .err()
            .ok_or("expected upward tier dependency error")?;
        assert!(
            upward_err.contains("upward") && upward_err.contains("symbiote-rt"),
            "unexpected error: {upward_err}"
        );

        // Restore t1a; out-of-range tier fails.
        dir.write(
            "crates/symbiote-t1a/Cargo.toml",
            "[package]\nname = \"symbiote-t1a\"\n[package.metadata.symbiote]\ntier = 9\n",
        )?;
        assert!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]).is_err());

        // Missing tier metadata fails.
        dir.write("crates/symbiote-t1a/Cargo.toml", "[package]\nname = \"symbiote-t1a\"\n")?;
        assert!(super::check_crate_tier_dependencies_with(&dir.path, &design, &[]).is_err());

        Ok(())
    }

    #[test]
    fn gherkin_implementation_leakage_check_extracts_steps_and_rejects_symbols_and_test_doubles()
    -> Result<(), String> {
        assert_eq!(
            extract_gherkin_step_text("    Given an empty EventLog"),
            Some("an empty EventLog")
        );
        assert_eq!(
            extract_gherkin_step_text("\tWhen\tadmitting Proposal 1:1"),
            Some("admitting Proposal 1:1")
        );
        assert_eq!(
            extract_gherkin_step_text("  Then admission succeeds"),
            Some("admission succeeds")
        );
        assert_eq!(
            extract_gherkin_step_text("  And EventId 1:1 is stored"),
            Some("EventId 1:1 is stored")
        );
        assert_eq!(
            extract_gherkin_step_text("  But rejected history stays empty"),
            Some("rejected history stays empty")
        );
        assert_eq!(extract_gherkin_step_text("Feature: Deterministic Simulation Testing"), None);
        assert_eq!(extract_gherkin_step_text("  Scenario: Clean scenario"), None);
        assert_eq!(extract_gherkin_step_text("  Givenness is not a step keyword"), None);

        assert_eq!(
            find_gherkin_implementation_leakage_in_step(
                "admission records EventId 1:1 in event_log.jsonl under --resume with deterministic order",
            ),
            None
        );

        let dir = TempDir::new("gherkin-leakage")?;
        dir.write(
            "spec/features/clean.feature",
            concat!(
                "Feature: Deterministic Simulation Testing\n",
                "  Rule: EventLog admission stays contract-level\n",
                "    @DEMO-01\n",
                "    Scenario: Admit root Proposal\n",
                "      Given an empty EventLog with deterministic ordering\n",
                "      When a producer submits Proposal 1:1 via --resume on event_log.jsonl\n",
                "      Then admission returns a sealed Accepted fact with EventId 1:1\n",
                "      And EventLog contains EventId 1:1\n",
                "      But rejected history stays empty\n",
            ),
        )?;
        assert_eq!(check_gherkin_no_implementation_leakage(&dir.path), Ok(()));

        for (label, bad_step, expected_fragment) in [
            ("rust path in Given", "      Given EventLog::new is empty\n", "::"),
            ("rust path in When", "      When EventLog::admit runs\n", "::"),
            ("rust path in Then", "      Then Refusal::MissingCause is returned\n", "::"),
            ("rust path in And", "      And TickOutcome::Completed finishes\n", "::"),
            ("rust path in But", "      But JobPhase::Cancelled is excluded\n", "::"),
            (
                "Fake prefix",
                "      Given a Coordinator over FakeProcessRunner\n",
                "FakeProcessRunner",
            ),
            (
                "quoted Fake prefix",
                "      When `FakeHttpTransport` responds\n",
                "FakeHttpTransport",
            ),
            ("InMemory prefix", "      Given an InMemoryEventLogStore\n", "InMemoryEventLogStore"),
            (
                "Scripted prefix",
                "      Given a ScriptedWorker with two responses\n",
                "ScriptedWorker",
            ),
            ("Deterministic prefix", "      And DeterministicEnv advances\n", "DeterministicEnv"),
        ] {
            dir.write(
                "spec/features/leak.feature",
                &format!("Feature: Leak\n  @DEMO-02\n  Scenario: Bad\n{bad_step}"),
            )?;
            let err = check_gherkin_no_implementation_leakage(&dir.path)
                .err()
                .ok_or_else(|| format!("expected `{label}` fixture to fail leakage check"))?;
            assert!(
                err.contains("leak.feature:4") && err.contains(expected_fragment),
                "fixture `{label}` produced unexpected error: {err}"
            );
        }

        Ok(())
    }
}
