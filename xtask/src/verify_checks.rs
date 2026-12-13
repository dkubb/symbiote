//! Mechanical SDLC ratchet checks invoked by `cargo xtask verify`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use proc_macro2::{TokenStream, TokenTree};
use syn::ext::IdentExt as _;

use crate::collect_files;

/// Polysemous English or external-protocol terms that appear in `spec/GLOSSARY.md`
/// `Forbidden Synonyms` but legitimately occur in canonical glossary definitions,
/// English verbs, or external HTTP/CLI boundaries without replacing a domain term.
const CONTEXT_SENSITIVE_SYNONYMS: &[&str] = &[
    "action",
    "committed",
    "dag",
    "entry",
    "item",
    "message",
    "prompt",
    "record",
    "request",
    "run",
    "slot",
    "status",
    "step",
    "stored",
    "version",
];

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
const UNVERIFIED_VERIN_CRATE_ALLOWLIST: &[&str] =
    &["apps/symbiote", "crates/symbiote-adapter-cli", "crates/symbiote-adapter-llm"];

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
    check_generic_json_schema_id(repo_root)?;
    Ok(())
}

/// Enforce the `Forbidden Synonyms` column from `spec/GLOSSARY.md` across
/// `spec/features/*.feature` and Rust doc comments (`///`, `//!`) in `crates/` and `apps/`.
pub(crate) fn check_glossary_forbidden_synonyms(repo_root: &Path) -> Result<(), String> {
    let glossary_path = repo_root.join("spec/GLOSSARY.md");
    let glossary_md = fs::read_to_string(&glossary_path)
        .map_err(|err| format!("failed to read `{}`: {err}", glossary_path.display()))?;
    let synonyms = parse_glossary_forbidden_synonyms(&glossary_md);
    if synonyms.is_empty() {
        return Err(format!("no forbidden synonyms parsed from `{}`", glossary_path.display()));
    }

    let mut feature_files = Vec::new();
    collect_files(&repo_root.join("spec/features"), &mut feature_files)?;
    feature_files.sort();
    for file in feature_files {
        if file.extension().and_then(|e| e.to_str()) != Some("feature") {
            continue;
        }
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        for (line_idx, line) in content.lines().enumerate() {
            if let Some((synonym, canonical)) = find_glossary_synonym_in_line(line, &synonyms) {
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
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            for (line_idx, line) in content.lines().enumerate() {
                let Some(doc_line) = extract_rust_doc_comment_line(line) else {
                    continue;
                };
                if let Some((synonym, canonical)) =
                    find_glossary_synonym_in_line(doc_line, &synonyms)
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

/// Parse `(synonym -> canonical_terms)` directly from the `Forbidden Synonyms` column
/// of `spec/GLOSSARY.md`.
fn parse_glossary_forbidden_synonyms(glossary_md: &str) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in glossary_md.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() < 4 {
            continue;
        }
        if cells[0].eq_ignore_ascii_case("Term")
            || cells[0].chars().all(|ch| ch == '-' || ch == ':' || ch.is_ascii_whitespace())
        {
            continue;
        }
        let canonical = cells[0].trim_matches('`').trim();
        if canonical.is_empty() {
            continue;
        }
        for synonym in extract_backtick_tokens(cells[3]) {
            let lowered = synonym.to_ascii_lowercase();
            if lowered.is_empty() {
                continue;
            }
            let entry = map.entry(lowered).or_default();
            if !entry.iter().any(|existing| existing == canonical) {
                entry.push(canonical.to_owned());
            }
        }
    }
    map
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

/// Enforce `gates.md` §3: whenever a Rust file or module defines both `mod tests`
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

/// Verify that every crate under `crates/` declaring `[package.metadata.verus] verify = true`
/// forwards `"<dep>/verus"` in its `[features]` `verus = [...]` list for every normal
/// workspace `symbiote-*` dependency that also declares `verify = true`.
pub(crate) fn check_verus_feature_forwarding(repo_root: &Path) -> Result<(), String> {
    let crates_dir = repo_root.join("crates");
    if !crates_dir.is_dir() {
        return Ok(());
    }

    let mut manifest_paths = Vec::new();
    let entries = fs::read_dir(&crates_dir)
        .map_err(|err| format!("failed to read `{}`: {err}", crates_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read crate entry: {err}"))?;
        let manifest = entry.path().join("Cargo.toml");
        if manifest.is_file() {
            manifest_paths.push(manifest);
        }
    }
    manifest_paths.sort();

    let mut manifests = Vec::new();
    let mut verified_crates = BTreeSet::new();
    for manifest_path in manifest_paths {
        let content = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let parsed = parse_crate_verus_manifest(&content)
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
        for (dep_key, dep_pkg) in &parsed.workspace_symbiote_deps {
            if !verified_crates.contains(dep_pkg) {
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
    workspace_symbiote_deps: Vec<(String, String)>,
    verus_feature_entries: Option<Vec<String>>,
}

#[derive(Clone, PartialEq, Eq)]
enum TomlSection {
    Other,
    Package,
    PackageMetadataVerus,
    Features,
    Dependencies,
    DependencyTable(String),
}

fn parse_crate_verus_manifest(cargo_toml: &str) -> Result<CrateVerusManifest, String> {
    let mut section = TomlSection::Other;
    let mut package_name: Option<String> = None;
    let mut verus_verified = false;
    let mut workspace_symbiote_deps: Vec<(String, String)> = Vec::new();
    let mut verus_feature_entries: Option<Vec<String>> = None;
    let mut collecting_verus_array = false;
    let mut verus_array_buf = String::new();
    let mut dep_table_pkg: Option<String> = None;

    for raw_line in cargo_toml.lines() {
        let stripped = strip_toml_comment(raw_line).trim();
        if stripped.is_empty() {
            continue;
        }

        if collecting_verus_array {
            verus_array_buf.push(' ');
            verus_array_buf.push_str(stripped);
            if let Some(entries) = try_finish_toml_string_array(&verus_array_buf) {
                verus_feature_entries = Some(entries);
                collecting_verus_array = false;
                verus_array_buf.clear();
            }
            continue;
        }

        if let Some(header) = stripped.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if let TomlSection::DependencyTable(ref dep_key) = section {
                record_dep_table_if_symbiote(
                    dep_key,
                    dep_table_pkg.take(),
                    &mut workspace_symbiote_deps,
                );
            }
            let header = header.trim();
            section = classify_toml_section(header);
            continue;
        }

        let Some((raw_key, raw_val)) = stripped.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().trim_matches('"').trim_matches('\'');
        let val = raw_val.trim();

        match &section {
            TomlSection::Package if key == "name" => {
                if let Some(name) = parse_toml_string(val) {
                    package_name = Some(name);
                }
            }
            TomlSection::PackageMetadataVerus if key == "verify" => {
                if val == "true" {
                    verus_verified = true;
                }
            }
            TomlSection::Features if key == "verus" => {
                if let Some(entries) = try_finish_toml_string_array(val) {
                    verus_feature_entries = Some(entries);
                } else if val.starts_with('[') {
                    collecting_verus_array = true;
                    verus_array_buf.clear();
                    verus_array_buf.push_str(val);
                }
            }
            TomlSection::Dependencies => {
                let pkg = extract_inline_package_name(val).unwrap_or_else(|| key.to_owned());
                if pkg.starts_with("symbiote-") {
                    workspace_symbiote_deps.push((key.to_owned(), pkg));
                }
            }
            TomlSection::DependencyTable(_) if key == "package" => {
                dep_table_pkg = parse_toml_string(val);
            }
            _ => {}
        }
    }

    if let TomlSection::DependencyTable(ref dep_key) = section {
        record_dep_table_if_symbiote(dep_key, dep_table_pkg, &mut workspace_symbiote_deps);
    }

    let package_name =
        package_name.ok_or_else(|| "missing `[package] name` in manifest".to_owned())?;

    Ok(CrateVerusManifest {
        package_name,
        verus_verified,
        workspace_symbiote_deps,
        verus_feature_entries,
    })
}

fn classify_toml_section(header: &str) -> TomlSection {
    match header {
        "package" => TomlSection::Package,
        "package.metadata.verus" => TomlSection::PackageMetadataVerus,
        "features" => TomlSection::Features,
        "dependencies" => TomlSection::Dependencies,
        other => {
            if let Some(dep_key) = other.strip_prefix("dependencies.") {
                let dep_key = dep_key.trim().trim_matches('"').trim_matches('\'');
                if !dep_key.is_empty() && !dep_key.contains('.') {
                    return TomlSection::DependencyTable(dep_key.to_owned());
                }
            }
            TomlSection::Other
        }
    }
}

fn record_dep_table_if_symbiote(
    dep_key: &str,
    explicit_pkg: Option<String>,
    out: &mut Vec<(String, String)>,
) {
    let pkg = explicit_pkg.unwrap_or_else(|| dep_key.to_owned());
    if pkg.starts_with("symbiote-") {
        out.push((dep_key.to_owned(), pkg));
    }
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_double && !in_single => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn parse_toml_string(val: &str) -> Option<String> {
    let trimmed = val.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(inner.to_owned());
    }
    if let Some(inner) = trimmed.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner.to_owned());
    }
    None
}

fn extract_inline_package_name(val: &str) -> Option<String> {
    let trimmed = val.trim();
    let inner = trimmed.strip_prefix('{')?.strip_suffix('}')?;
    for part in inner.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim() == "package" {
            return parse_toml_string(v);
        }
    }
    None
}

fn try_finish_toml_string_array(buf: &str) -> Option<Vec<String>> {
    let start = buf.find('[')?;
    let bytes = buf.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut end = None;
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b']' if !in_double && !in_single => {
                end = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let end = end?;
    let inner = &buf[start + 1..end];
    let mut items = Vec::new();
    for part in inner.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(s) = parse_toml_string(trimmed) {
            items.push(s);
        }
    }
    Some(items)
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
            let mut rs_files = Vec::new();
            collect_files(&src_dir, &mut rs_files)?;
            rs_files.sort();

            let mut uses_verin = false;
            for file in rs_files {
                if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let content = fs::read_to_string(&file)
                    .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
                if source_uses_verin_macros(&content)
                    .map_err(|err| format!("failed to parse `{}`: {err}", file.display()))?
                {
                    uses_verin = true;
                    break;
                }
            }

            if !uses_verin {
                continue;
            }

            let manifest_path = pkg_dir.join("Cargo.toml");
            let manifest_content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            let parsed = parse_crate_verus_manifest(&manifest_content)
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
}

fn unraw_ident(ident: &syn::Ident) -> String {
    ident.unraw().to_string()
}

fn flatten_syn_use_tree(
    tree: &syn::UseTree,
    leading_colon: bool,
    prefix: &[String],
    out: &mut Vec<SynUseBinding>,
) {
    match tree {
        syn::UseTree::Path(path_node) => {
            let mut next = prefix.to_vec();
            let seg = unraw_ident(&path_node.ident);
            if seg != "self" {
                next.push(seg);
            }
            flatten_syn_use_tree(&path_node.tree, leading_colon, &next, out);
        }
        syn::UseTree::Name(name_node) => {
            let seg = unraw_ident(&name_node.ident);
            let mut full = prefix.to_vec();
            if seg != "self" {
                full.push(seg);
            }
            if let Some(last) = full.last().cloned() {
                out.push(SynUseBinding { leading_colon, path: full, local_name: Some(last) });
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
                out.push(SynUseBinding { leading_colon, path: full, local_name: Some(alias) });
            }
        }
        syn::UseTree::Glob(_) => {
            out.push(SynUseBinding { leading_colon, path: prefix.to_vec(), local_name: None });
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                flatten_syn_use_tree(item, leading_colon, prefix, out);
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
                flatten_syn_use_tree(
                    &item_use.tree,
                    item_use.leading_colon.is_some(),
                    &[],
                    &mut bindings,
                );
            }
            syn::Item::ExternCrate(ext) => {
                let crate_name = unraw_ident(&ext.ident);
                if let Some((_, alias_ident)) = &ext.rename {
                    let alias = unraw_ident(alias_ident);
                    if alias != "_" {
                        bindings.push(SynUseBinding {
                            leading_colon: true,
                            path: vec![crate_name],
                            local_name: Some(alias),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    bindings
}

#[derive(Debug, Clone)]
struct VerinScope {
    crates: BTreeSet<String>,
    preludes: BTreeSet<String>,
    attrs: BTreeSet<String>,
}

impl VerinScope {
    fn root() -> Self {
        Self {
            crates: BTreeSet::from(["verin".to_owned()]),
            preludes: BTreeSet::new(),
            attrs: BTreeSet::new(),
        }
    }

    fn apply_bindings(&mut self, bindings: &[SynUseBinding], parent: Option<&Self>) {
        loop {
            let prev = (self.crates.len(), self.preludes.len(), self.attrs.len());
            for binding in bindings {
                self.apply_single_binding(binding, parent);
            }
            if (self.crates.len(), self.preludes.len(), self.attrs.len()) == prev {
                break;
            }
        }
    }

    fn apply_single_binding(&mut self, binding: &SynUseBinding, parent: Option<&Self>) {
        let segs: Vec<&str> = binding.path.iter().map(String::as_str).collect();
        if !binding.leading_colon
            && let Some(parent_scope) = parent
            && let ["super", rest @ ..] = segs.as_slice()
        {
            self.apply_super_binding(rest, binding.local_name.as_deref(), parent_scope);
            return;
        }
        self.apply_direct_binding(binding.leading_colon, &segs, binding.local_name.as_deref());
    }

    fn apply_super_binding(&mut self, rest: &[&str], local_name: Option<&str>, parent: &Self) {
        match rest {
            [] if local_name.is_none() => {
                self.crates.extend(parent.crates.iter().cloned());
                self.preludes.extend(parent.preludes.iter().cloned());
                self.attrs.extend(parent.attrs.iter().cloned());
            }
            [name] => {
                if parent.crates.contains(*name) {
                    if let Some(alias) = local_name {
                        self.crates.insert(alias.to_owned());
                    } else {
                        self.preludes.insert("prelude".to_owned());
                        self.insert_all_verin_macros();
                    }
                }
                if parent.preludes.contains(*name) {
                    if let Some(alias) = local_name {
                        self.preludes.insert(alias.to_owned());
                    } else {
                        self.insert_all_verin_macros();
                    }
                }
                if parent.attrs.contains(*name)
                    && let Some(alias) = local_name
                {
                    self.attrs.insert(alias.to_owned());
                }
            }
            [root, "prelude"] if parent.crates.contains(*root) => {
                if let Some(alias) = local_name {
                    self.preludes.insert(alias.to_owned());
                } else {
                    self.insert_all_verin_macros();
                }
            }
            [root, item] if parent.crates.contains(*root) && VERIN_ATTR_MACROS.contains(item) => {
                if let Some(alias) = local_name {
                    self.attrs.insert(alias.to_owned());
                }
            }
            [root, "prelude", item]
                if parent.crates.contains(*root) && VERIN_ATTR_MACROS.contains(item) =>
            {
                if let Some(alias) = local_name {
                    self.attrs.insert(alias.to_owned());
                }
            }
            [pre, item] if parent.preludes.contains(*pre) && VERIN_ATTR_MACROS.contains(item) => {
                if let Some(alias) = local_name {
                    self.attrs.insert(alias.to_owned());
                }
            }
            _ => {}
        }
    }

    fn apply_direct_binding(
        &mut self,
        leading_colon: bool,
        segs: &[&str],
        local_name: Option<&str>,
    ) {
        let is_verin_root = |root: &str| {
            if leading_colon { root == "verin" } else { self.crates.contains(root) }
        };
        match segs {
            [root] if is_verin_root(root) => {
                if let Some(alias) = local_name {
                    self.crates.insert(alias.to_owned());
                } else {
                    self.preludes.insert("prelude".to_owned());
                    self.insert_all_verin_macros();
                }
            }
            [root, "prelude"] if is_verin_root(root) => {
                if let Some(alias) = local_name {
                    self.preludes.insert(alias.to_owned());
                } else {
                    self.insert_all_verin_macros();
                }
            }
            [root, item] if is_verin_root(root) && VERIN_ATTR_MACROS.contains(item) => {
                if let Some(alias) = local_name {
                    self.attrs.insert(alias.to_owned());
                }
            }
            [root, "prelude", item] if is_verin_root(root) && VERIN_ATTR_MACROS.contains(item) => {
                if let Some(alias) = local_name {
                    self.attrs.insert(alias.to_owned());
                }
            }
            [pre] if !leading_colon && self.preludes.contains(*pre) => {
                if let Some(alias) = local_name {
                    self.preludes.insert(alias.to_owned());
                } else {
                    self.insert_all_verin_macros();
                }
            }
            [pre, item]
                if !leading_colon
                    && self.preludes.contains(*pre)
                    && VERIN_ATTR_MACROS.contains(item) =>
            {
                if let Some(alias) = local_name {
                    self.attrs.insert(alias.to_owned());
                }
            }
            [item] if !leading_colon && self.attrs.contains(*item) => {
                if let Some(alias) = local_name {
                    self.attrs.insert(alias.to_owned());
                }
            }
            _ => {}
        }
    }

    fn insert_all_verin_macros(&mut self) {
        for &macro_name in VERIN_ATTR_MACROS {
            self.attrs.insert(macro_name.to_owned());
        }
    }
}

fn meta_uses_verin(meta: &syn::Meta, scope: &VerinScope) -> bool {
    let path = meta.path();
    let has_leading = path.leading_colon.is_some();
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let is_verin_root = |root: &str| {
        if has_leading { root == "verin" } else { scope.crates.contains(root) }
    };

    let direct = match seg_refs.as_slice() {
        [root, item] if VERIN_ATTR_MACROS.contains(item) => {
            is_verin_root(root) || (!has_leading && scope.preludes.contains(*root))
        }
        [root, "prelude", item] if VERIN_ATTR_MACROS.contains(item) => is_verin_root(root),
        [item] if !has_leading => scope.attrs.contains(*item),
        _ => false,
    };
    if direct {
        return true;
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
            return nested.iter().any(|item| meta_uses_verin(item, scope));
        }
    }
    false
}

fn attrs_use_verin(attrs: &[syn::Attribute], scope: &VerinScope) -> bool {
    attrs.iter().any(|attr| meta_uses_verin(&attr.meta, scope))
}

fn items_use_verin(items: &[syn::Item], scope: &VerinScope) -> bool {
    for item in items {
        if item_uses_verin(item, scope) {
            return true;
        }
    }
    false
}

fn block_uses_verin(block: &syn::Block, enclosing: &VerinScope) -> bool {
    let mut scope = enclosing.clone();
    let local_items: Vec<&syn::Item> = block
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            syn::Stmt::Item(item) => Some(item),
            _ => None,
        })
        .collect();
    if !local_items.is_empty() {
        let bindings = collect_item_use_bindings(local_items.iter().copied());
        scope.apply_bindings(&bindings, None);
    }
    for stmt in &block.stmts {
        if let syn::Stmt::Item(item) = stmt
            && item_uses_verin(item, &scope)
        {
            return true;
        }
    }
    false
}

fn item_uses_verin(item: &syn::Item, scope: &VerinScope) -> bool {
    match item {
        syn::Item::Struct(s) => attrs_use_verin(&s.attrs, scope),
        syn::Item::Enum(e) => attrs_use_verin(&e.attrs, scope),
        syn::Item::Union(u) => attrs_use_verin(&u.attrs, scope),
        syn::Item::Type(t) => attrs_use_verin(&t.attrs, scope),
        syn::Item::Const(c) => attrs_use_verin(&c.attrs, scope),
        syn::Item::Static(s) => attrs_use_verin(&s.attrs, scope),
        syn::Item::Fn(f) => attrs_use_verin(&f.attrs, scope) || block_uses_verin(&f.block, scope),
        syn::Item::Mod(m) => {
            if attrs_use_verin(&m.attrs, scope) {
                return true;
            }
            if let Some((_, mod_items)) = &m.content {
                let mut child_scope = VerinScope::root();
                let bindings = collect_item_use_bindings(mod_items.iter());
                child_scope.apply_bindings(&bindings, Some(scope));
                return items_use_verin(mod_items, &child_scope);
            }
            false
        }
        syn::Item::Impl(imp) => {
            attrs_use_verin(&imp.attrs, scope)
                || imp.items.iter().any(|impl_item| match impl_item {
                    syn::ImplItem::Fn(f) => {
                        attrs_use_verin(&f.attrs, scope) || block_uses_verin(&f.block, scope)
                    }
                    syn::ImplItem::Const(c) => attrs_use_verin(&c.attrs, scope),
                    syn::ImplItem::Type(t) => attrs_use_verin(&t.attrs, scope),
                    _ => false,
                })
        }
        syn::Item::Trait(tr) => {
            attrs_use_verin(&tr.attrs, scope)
                || tr.items.iter().any(|trait_item| match trait_item {
                    syn::TraitItem::Fn(f) => {
                        attrs_use_verin(&f.attrs, scope)
                            || f.default.as_ref().is_some_and(|b| block_uses_verin(b, scope))
                    }
                    syn::TraitItem::Const(c) => attrs_use_verin(&c.attrs, scope),
                    syn::TraitItem::Type(t) => attrs_use_verin(&t.attrs, scope),
                    _ => false,
                })
        }
        _ => false,
    }
}

fn source_uses_verin_macros(source: &str) -> Result<bool, String> {
    let parsed = syn::parse_file(source).map_err(|err| err.to_string())?;
    let mut root_scope = VerinScope::root();
    let bindings = collect_item_use_bindings(parsed.items.iter());
    root_scope.apply_bindings(&bindings, None);
    Ok(attrs_use_verin(&parsed.attrs, &root_scope) || items_use_verin(&parsed.items, &root_scope))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UseBinding {
    path: Vec<String>,
    local_name: Option<String>,
}

fn is_double_colon(tokens: &[RustToken], idx: usize) -> bool {
    matches!(
        (tokens.get(idx), tokens.get(idx + 1)),
        (
            Some(RustToken { kind: RustTokenKind::Punct(b':'), .. }),
            Some(RustToken { kind: RustTokenKind::Punct(b':'), .. }),
        )
    )
}

fn parse_use_tree(
    tokens: &[RustToken],
    idx: &mut usize,
    prefix: &[String],
    out: &mut Vec<UseBinding>,
) {
    if prefix.is_empty() && is_double_colon(tokens, *idx) {
        *idx += 2;
    }

    let mut path = prefix.to_vec();
    loop {
        match tokens.get(*idx).map(|t| &t.kind) {
            Some(RustTokenKind::Punct(b'*')) => {
                *idx += 1;
                out.push(UseBinding { path, local_name: None });
                return;
            }
            Some(RustTokenKind::Punct(b'{')) => {
                *idx += 1;
                while *idx < tokens.len()
                    && !matches!(tokens[*idx].kind, RustTokenKind::Punct(b'}'))
                {
                    let before = *idx;
                    parse_use_tree(tokens, idx, &path, out);
                    if matches!(tokens.get(*idx).map(|t| &t.kind), Some(RustTokenKind::Punct(b',')))
                        || *idx == before
                    {
                        *idx += 1;
                    } else {
                        break;
                    }
                }
                if matches!(tokens.get(*idx).map(|t| &t.kind), Some(RustTokenKind::Punct(b'}'))) {
                    *idx += 1;
                }
                return;
            }
            Some(RustTokenKind::Ident(seg)) => {
                let seg = seg.clone();
                *idx += 1;
                if seg != "self" {
                    path.push(seg);
                }
                if is_double_colon(tokens, *idx) {
                    *idx += 2;
                    continue;
                }
                if matches!(
                    tokens.get(*idx).map(|t| &t.kind),
                    Some(RustTokenKind::Ident(kw)) if kw == "as"
                ) {
                    *idx += 1;
                    if let Some(RustToken { kind: RustTokenKind::Ident(alias), .. }) =
                        tokens.get(*idx)
                    {
                        let alias = alias.clone();
                        *idx += 1;
                        if alias != "_" && !path.is_empty() {
                            out.push(UseBinding { path, local_name: Some(alias) });
                        }
                    }
                    return;
                }
                if let Some(last) = path.last().cloned() {
                    out.push(UseBinding { path, local_name: Some(last) });
                }
                return;
            }
            _ => return,
        }
    }
}

fn collect_use_bindings(tokens: &[RustToken]) -> Vec<UseBinding> {
    let mut bindings = Vec::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        if matches!(&tokens[idx].kind, RustTokenKind::Ident(kw) if kw == "use") {
            let next_is_capture =
                matches!(tokens.get(idx + 1).map(|t| &t.kind), Some(RustTokenKind::Punct(b'<')));
            idx += 1;
            if !next_is_capture {
                parse_use_tree(tokens, &mut idx, &[], &mut bindings);
            }
            continue;
        }
        if matches!(&tokens[idx].kind, RustTokenKind::Ident(kw) if kw == "extern")
            && matches!(tokens.get(idx + 1).map(|t| &t.kind), Some(RustTokenKind::Ident(kw)) if kw == "crate")
            && let Some(RustToken { kind: RustTokenKind::Ident(crate_name), .. }) =
                tokens.get(idx + 2)
        {
            if matches!(tokens.get(idx + 3).map(|t| &t.kind), Some(RustTokenKind::Ident(kw)) if kw == "as")
                && let Some(RustToken { kind: RustTokenKind::Ident(alias), .. }) =
                    tokens.get(idx + 4)
            {
                if alias != "_" {
                    bindings.push(UseBinding {
                        path: vec![crate_name.clone()],
                        local_name: Some(alias.clone()),
                    });
                }
                idx += 5;
                continue;
            }
            idx += 3;
            continue;
        }
        idx += 1;
    }
    bindings
}

fn find_matching_delimiter(
    tokens: &[RustToken],
    open_idx: usize,
    open: u8,
    close: u8,
) -> Option<usize> {
    let mut depth = 0usize;
    let mut idx = open_idx;
    while idx < tokens.len() {
        match tokens[idx].kind {
            RustTokenKind::Punct(b) if b == open => depth += 1,
            RustTokenKind::Punct(b) if b == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

/// Enforce that every manual generic `impl<...> ... JsonSchema for ...` in
/// `crates/` and `apps/` overrides `fn schema_id()` so distinct type
/// parameterizations never collide on a shared constant `$defs` identity.
pub(crate) fn check_generic_json_schema_id(repo_root: &Path) -> Result<(), String> {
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
            if let Some(line) = find_generic_json_schema_impl_missing_schema_id(&content) {
                return Err(format!(
                    "generic `JsonSchema` impl missing `fn schema_id` in `{}:{line}`",
                    file.display(),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RustToken {
    kind: RustTokenKind,
    line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RustTokenKind {
    Ident(String),
    Lifetime,
    Punct(u8),
}

fn tokenize_rust_tokens(source: &str) -> Vec<RustToken> {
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
        if b == b'\'' && i + 1 < len && is_ident_start(bytes[i + 1]) {
            let mut j = i + 2;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j < len && bytes[j] == b'\'' {
                i = j + 1;
                continue;
            }
            tokens.push(RustToken { kind: RustTokenKind::Lifetime, line });
            i = j;
            continue;
        }
        if let Some((next_i, added_lines)) = try_skip_literal_or_raw_ident(source, i) {
            i = next_i;
            line += added_lines;
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            let ident_line = line;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(RustToken {
                kind: RustTokenKind::Ident(source[start..i].to_owned()),
                line: ident_line,
            });
            continue;
        }
        tokens.push(RustToken { kind: RustTokenKind::Punct(b), line });
        i += 1;
    }

    tokens
}

fn collect_json_schema_aliases(bindings: &[UseBinding]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut crate_aliases: BTreeSet<String> = BTreeSet::from(["schemars".to_owned()]);
    let mut trait_aliases: BTreeSet<String> = BTreeSet::from(["JsonSchema".to_owned()]);

    loop {
        let prev = (crate_aliases.len(), trait_aliases.len());
        for binding in bindings {
            match binding.path.as_slice() {
                [root] if crate_aliases.contains(root) => {
                    if let Some(alias) = &binding.local_name {
                        crate_aliases.insert(alias.clone());
                    }
                }
                [root, item] if crate_aliases.contains(root) && item == "JsonSchema" => {
                    if let Some(alias) = &binding.local_name {
                        trait_aliases.insert(alias.clone());
                    }
                }
                _ => {}
            }
        }
        if (crate_aliases.len(), trait_aliases.len()) == prev {
            break;
        }
    }

    (crate_aliases, trait_aliases)
}

fn find_matching_angle_bracket(tokens: &[RustToken], open_idx: usize) -> Option<(usize, bool)> {
    let mut angle = 0usize;
    let mut brace = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut has_type_param = false;
    let mut idx = open_idx;
    while idx < tokens.len() {
        let prev_is_minus =
            idx > open_idx && matches!(tokens[idx - 1].kind, RustTokenKind::Punct(b'-'));
        match &tokens[idx].kind {
            RustTokenKind::Punct(b'{') => brace += 1,
            RustTokenKind::Punct(b'}') => brace = brace.saturating_sub(1),
            RustTokenKind::Punct(b'(') => paren += 1,
            RustTokenKind::Punct(b')') => paren = paren.saturating_sub(1),
            RustTokenKind::Punct(b'[') => bracket += 1,
            RustTokenKind::Punct(b']') => bracket = bracket.saturating_sub(1),
            RustTokenKind::Punct(b'<') if brace == 0 => angle += 1,
            RustTokenKind::Punct(b'>') if brace == 0 && !prev_is_minus => {
                angle = angle.saturating_sub(1);
                if angle == 0 {
                    return Some((idx, has_type_param));
                }
            }
            RustTokenKind::Ident(name)
                if angle == 1 && brace == 0 && paren == 0 && bracket == 0 && name != "const" =>
            {
                has_type_param = true;
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

fn find_impl_body_open_brace(tokens: &[RustToken], start: usize) -> Option<usize> {
    let mut angle = 0usize;
    let mut bracket = 0usize;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut cursor = start;
    while cursor < tokens.len() {
        let at_top_level = angle == 0 && bracket == 0 && paren == 0 && brace == 0;
        let prev_is_minus =
            cursor > start && matches!(tokens[cursor - 1].kind, RustTokenKind::Punct(b'-'));
        match tokens[cursor].kind {
            RustTokenKind::Punct(b'{') if at_top_level => return Some(cursor),
            RustTokenKind::Punct(b';') if at_top_level => return None,
            RustTokenKind::Punct(b'{') => brace += 1,
            RustTokenKind::Punct(b'}') => brace = brace.saturating_sub(1),
            RustTokenKind::Punct(b'[') => bracket += 1,
            RustTokenKind::Punct(b']') => bracket = bracket.saturating_sub(1),
            RustTokenKind::Punct(b'(') => paren += 1,
            RustTokenKind::Punct(b')') => paren = paren.saturating_sub(1),
            RustTokenKind::Punct(b'<') if brace == 0 => angle += 1,
            RustTokenKind::Punct(b'>') if brace == 0 && !prev_is_minus => {
                angle = angle.saturating_sub(1);
            }
            _ => {}
        }
        cursor += 1;
    }
    None
}

fn header_implements_json_schema(
    header: &[RustToken],
    crate_aliases: &BTreeSet<String>,
    trait_aliases: &BTreeSet<String>,
) -> bool {
    let mut angle = 0usize;
    let mut bracket = 0usize;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut for_idx = None;
    for (idx, token) in header.iter().enumerate() {
        let at_top_level = angle == 0 && bracket == 0 && paren == 0 && brace == 0;
        let prev_is_minus = idx > 0 && matches!(header[idx - 1].kind, RustTokenKind::Punct(b'-'));
        match &token.kind {
            RustTokenKind::Ident(kw) if at_top_level && kw == "for" => {
                for_idx = Some(idx);
                break;
            }
            RustTokenKind::Punct(b'{') => brace += 1,
            RustTokenKind::Punct(b'}') => brace = brace.saturating_sub(1),
            RustTokenKind::Punct(b'[') => bracket += 1,
            RustTokenKind::Punct(b']') => bracket = bracket.saturating_sub(1),
            RustTokenKind::Punct(b'(') => paren += 1,
            RustTokenKind::Punct(b')') => paren = paren.saturating_sub(1),
            RustTokenKind::Punct(b'<') if brace == 0 => angle += 1,
            RustTokenKind::Punct(b'>') if brace == 0 && !prev_is_minus => {
                angle = angle.saturating_sub(1);
            }
            _ => {}
        }
    }

    let Some(for_pos) = for_idx else {
        return false;
    };
    let trait_tokens = &header[..for_pos];
    let mut cursor = 0usize;
    let has_leading_colons = is_double_colon(trait_tokens, cursor);
    if has_leading_colons {
        cursor += 2;
    }

    let mut segments = Vec::new();
    while let Some(RustToken { kind: RustTokenKind::Ident(seg), .. }) = trait_tokens.get(cursor) {
        segments.push(seg.as_str());
        cursor += 1;
        if is_double_colon(trait_tokens, cursor) {
            cursor += 2;
        } else {
            break;
        }
    }

    match segments.as_slice() {
        [name] if !has_leading_colons => trait_aliases.contains(*name),
        [root, "JsonSchema"] => {
            if has_leading_colons {
                *root == "schemars"
            } else {
                crate_aliases.contains(*root)
            }
        }
        [.., "JsonSchema"] => true,
        _ => false,
    }
}

fn body_defines_schema_id(body: &[RustToken]) -> bool {
    let mut depth = 0usize;
    let mut idx = 0usize;
    while idx < body.len() {
        match &body[idx].kind {
            RustTokenKind::Punct(b'{') => depth += 1,
            RustTokenKind::Punct(b'}') => depth = depth.saturating_sub(1),
            RustTokenKind::Ident(kw) if depth == 0 && kw == "fn" => {
                if let Some(RustToken { kind: RustTokenKind::Ident(name), .. }) = body.get(idx + 1)
                    && name == "schema_id"
                {
                    return true;
                }
            }
            _ => {}
        }
        idx += 1;
    }
    false
}

fn find_generic_json_schema_impl_missing_schema_id(source: &str) -> Option<usize> {
    let tokens = tokenize_rust_tokens(source);
    let bindings = collect_use_bindings(&tokens);
    let (crate_aliases, trait_aliases) = collect_json_schema_aliases(&bindings);
    let mut idx = 0usize;
    while idx < tokens.len() {
        if !matches!(&tokens[idx].kind, RustTokenKind::Ident(kw) if kw == "impl") {
            idx += 1;
            continue;
        }
        let impl_line = tokens[idx].line;
        if !matches!(tokens.get(idx + 1).map(|t| &t.kind), Some(RustTokenKind::Punct(b'<'))) {
            idx += 1;
            continue;
        }
        let Some((close_angle, has_type_param)) = find_matching_angle_bracket(&tokens, idx + 1)
        else {
            idx += 1;
            continue;
        };
        if !has_type_param {
            idx = close_angle + 1;
            continue;
        }
        let Some(open_brace) = find_impl_body_open_brace(&tokens, close_angle + 1) else {
            idx = close_angle + 1;
            continue;
        };
        let header = &tokens[(close_angle + 1)..open_brace];
        let Some(close_brace) = find_matching_delimiter(&tokens, open_brace, b'{', b'}') else {
            break;
        };
        if header_implements_json_schema(header, &crate_aliases, &trait_aliases) {
            let body = &tokens[(open_brace + 1)..close_brace];
            if !body_defines_schema_id(body) {
                return Some(impl_line);
            }
        }
        idx = close_brace + 1;
    }
    None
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        CONTEXT_SENSITIVE_SYNONYMS, check_glossary_forbidden_synonyms,
        check_no_load_snapshot_unwrap_or_default, check_no_oracle_fingerprint_sort,
        check_no_oracle_fingerprint_sort_in_source, check_no_personal_paths,
        check_skills_artifacts, check_tests_before_proptests,
        check_tests_before_proptests_in_source, check_verin_crates_enable_verus_with_allowlist,
        check_verus_feature_forwarding, extract_relative_markdown_links,
        extract_rust_doc_comment_line, find_glossary_synonym_in_line,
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
    fn parses_forbidden_synonyms_from_glossary_markdown() {
        let md = "\
| Term | Role | Definition (Strict STE) | Forbidden Synonyms |
| --- | --- | --- | --- |
| `EventLog` | Noun | Append-only history. | `ledger`, `journal`, `audit_trail` |
| `Token` | Noun | Colored mark. | `message`, `envelope` |
| `Proposal` | Noun | Input claim. | `request`, `envelope` |
";
        let map = parse_glossary_forbidden_synonyms(md);
        assert_eq!(map.get("ledger").map(Vec::as_slice), Some(&["EventLog".to_owned()][..]));
        assert_eq!(map.get("audit_trail").map(Vec::as_slice), Some(&["EventLog".to_owned()][..]));
        assert_eq!(
            map.get("envelope").map(Vec::as_slice),
            Some(&["Token".to_owned(), "Proposal".to_owned()][..])
        );
    }

    #[test]
    fn glossary_synonym_matching_catches_unambiguous_leaks_and_skips_valid_identifiers() {
        let md = "\
| Term | Role | Definition | Forbidden Synonyms |
| --- | --- | --- | --- |
| `EventLog` | Noun | History. | `ledger`, `journal`, `audit_trail` |
| `Terminal` | Noun | Endpoint. | `dead_end`, `drop_sink` |
| `Context` | Noun | Items. | `memory`, `bag` |
| `SessionDisposition` | Noun | Output. | `sched_result`, `status` |
| `Fact` | Noun | Event. | `entry`, `record` |
| `PetriNet` | Noun | Net. | `graph`, `dag` |
";
        let synonyms = parse_glossary_forbidden_synonyms(md);

        assert_eq!(
            find_glossary_synonym_in_line("Append facts to the ledger.", &synonyms),
            Some(("ledger".to_owned(), "EventLog".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Record in `audit_trail` store.", &synonyms),
            Some(("audit_trail".to_owned(), "EventLog".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Route to a dead_end place.", &synonyms),
            Some(("dead_end".to_owned(), "Terminal".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Keep Context in memory.", &synonyms),
            Some(("memory".to_owned(), "Context".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Return sched_result value.", &synonyms),
            Some(("sched_result".to_owned(), "SessionDisposition".to_owned()))
        );
        assert_eq!(
            find_glossary_synonym_in_line("Write to the LEDGER store.", &synonyms),
            Some(("ledger".to_owned(), "EventLog".to_owned()))
        );

        // Zero false positives on valid Rust identifiers, hyphenated compounds, and qualified paths.
        assert_eq!(
            find_glossary_synonym_in_line("Check ArtifactStatus and CausalRecord.", &synonyms),
            None
        );
        assert_eq!(
            find_glossary_synonym_in_line("Pure in-memory PatternCatalog.", &synonyms),
            None
        );
        assert_eq!(
            find_glossary_synonym_in_line("Use dag-chart and WorkflowGraph.", &synonyms),
            None
        );
        assert_eq!(find_glossary_synonym_in_line("See crate::ledger::Helper.", &synonyms), None);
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
            "| Term | Role | Def | Forbidden Synonyms |\n| --- | --- | --- | --- |\n| `EventLog` | Noun | History. | `ledger` |\n",
        )?;
        dir.write("spec/features/clean.feature", "Feature: EventLog\n  Scenario: Admit\n")?;
        dir.write("crates/demo/src/lib.rs", "/// Clean EventLog doc.\npub struct Demo;\n")?;
        assert_eq!(check_glossary_forbidden_synonyms(&dir.path), Ok(()));

        dir.write("crates/demo/src/lib.rs", "/// Writes to the ledger.\npub struct Demo;\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write("crates/demo/src/lib.rs", "//! Module ledger docs.\npub struct Demo;\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write("crates/demo/src/lib.rs", "/// Clean EventLog doc.\npub struct Demo;\n")?;
        dir.write("spec/features/leak.feature", "Feature: Bad\n  Given a ledger\n")?;
        assert!(check_glossary_forbidden_synonyms(&dir.path).is_err());

        dir.write("spec/GLOSSARY.md", "# Empty glossary\n")?;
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
        let parsed = parse_crate_verus_manifest(toml)?;
        assert_eq!(parsed.package_name, "symbiote-sim");
        assert!(parsed.verus_verified);
        assert_eq!(
            parsed.workspace_symbiote_deps,
            vec![
                ("symbiote-petri".to_owned(), "symbiote-petri".to_owned()),
                ("petri_alias".to_owned(), "symbiote-atlas".to_owned()),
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
        Ok(())
    }

    #[test]
    fn verus_feature_forwarding_enforces_cross_crate_forwarding() -> Result<(), String> {
        let dir = TempDir::new("verus-forwarding")?;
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
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(valid), None);

        let missing = r#"
            impl<A, G> schemars::JsonSchema for Bad<A, G> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Bad") }
                // fn schema_id() -> Cow<'static, str> { ... }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(missing), Some(2));

        let imported = r#"
            impl<T: JsonSchema> JsonSchema for ImportedBad<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("ImportedBad") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(imported), Some(2));

        // Codex Pass 14 edge case 1: aliased `use schemars::JsonSchema as SchemaTrait`.
        let aliased_bad = r#"
            use schemars::JsonSchema as SchemaTrait;
            impl<T> SchemaTrait for AliasedBad<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("AliasedBad") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(aliased_bad), Some(3));
        let aliased_ok = r#"
            use schemars::JsonSchema as SchemaTrait;
            impl<T> SchemaTrait for AliasedOk<T> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("AliasedOk") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("AliasedOk") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(aliased_ok), None);

        // Codex Pass 14 edge case 2: array types with `;` inside `[]`/`<>` (e.g., `Wrapper<[T; 2]>`).
        let array_bad = r#"
            impl<T> schemars::JsonSchema for Wrapper<[T; 2]> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(array_bad), Some(2));
        let array_ok = r#"
            impl<T> schemars::JsonSchema for Wrapper<[T; 2]> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(array_ok), None);

        // Codex Pass 14 edge case 3: const-generic brace expressions inside `<>` (e.g., `Wrapper<T, { 1 + 1 }>`).
        let const_brace_bad = r#"
            impl<T> schemars::JsonSchema for Wrapper<T, { 1 + 1 }> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(
            super::find_generic_json_schema_impl_missing_schema_id(const_brace_bad),
            Some(2)
        );
        let const_brace_ok = r#"
            impl<T> schemars::JsonSchema for Wrapper<T, { 1 + 1 }> {
                fn schema_name() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn schema_id() -> Cow<'static, str> { Cow::Borrowed("Wrapper") }
                fn json_schema(g: &mut SchemaGenerator) -> Schema { todo!() }
            }
        "#;
        assert_eq!(super::find_generic_json_schema_impl_missing_schema_id(const_brace_ok), None);

        let dir = TempDir::new("generic-schema-id")?;
        dir.write("crates/demo/src/lib.rs", valid)?;
        assert_eq!(super::check_generic_json_schema_id(&dir.path), Ok(()));

        dir.write("crates/demo/src/lib.rs", missing)?;
        assert!(super::check_generic_json_schema_id(&dir.path).is_err());
        Ok(())
    }
}
