//! Gherkin feature `@TAG` parity and implementation-leakage checks.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use regex_lite::Regex;
use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};

use crate::collect_files;
use crate::domain::{GherkinStepKeyword, ScenarioTag};

use super::syn_helpers::unraw_ident;

// Intentionally unanchored token extractor bounded to `ScenarioTagPrefix` (1..=32)
// and `ScenarioTagDigits` (1..=16); caller validates surrounding ASCII boundaries.
static SCENARIO_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"@[A-Z]{1,32}-[0-9]{1,16}").expect("SCENARIO_TAG_RE must compile")
});

// Intentionally unanchored ASCII identifier extractor for Gherkin step lines.
static ASCII_IDENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("ASCII_IDENT_RE must compile")
});

// Anchored prefix matcher for forbidden test-double identifier prefixes.
static FORBIDDEN_TEST_DOUBLE_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^(Fake|InMemory|Scripted|Deterministic)")
        .expect("FORBIDDEN_TEST_DOUBLE_PREFIX_RE must compile")
});

// Anchored matcher for leaked Rust `SCREAMING_SNAKE_CASE` constants requiring
// at least one underscore so ordinary uppercase acronyms (`JSON`, `UTF-8`, `CLI`,
// `DST`, `HTTP`, `API`, `NDJSON`, `SSE`, `ID`, `PID`, `GID`, `UUID`, `SHA-1`,
// `SHA-256`, `EOF`, `POSIX`, `ENOSPC`, `TCB`, `OK`, `FIFO`, `V1`, `V2`, `L1`..`L4`)
// and `@TAG` IDs are never flagged.
static FORBIDDEN_SCREAMING_SNAKE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^[A-Z][A-Z0-9]*_[A-Z0-9_]+$").expect("FORBIDDEN_SCREAMING_SNAKE_RE must compile")
});

/// Rust crate names forbidden from leaking into clean-room Gherkin step prose.
const FORBIDDEN_RUST_CRATE_NAMES: &[&str] = &[
    "serde_json",
    "serde",
    "yaml_rust2",
    "thiserror",
    "proptest",
    "schemars",
    "clap",
    "ctrlc",
    "verin",
    "vstd",
    "regex_lite",
];

type ScenarioTagLocations = BTreeMap<ScenarioTag, String>;

fn line_has_dst_tag(line: &str) -> bool {
    line.trim().split_ascii_whitespace().any(|tok| tok == "@DST")
}

fn flush_dst_tag_block(
    file: &Path,
    dst_line: &mut Option<usize>,
    block_tags: &mut Vec<ScenarioTag>,
    dst_declared: &mut ScenarioTagLocations,
) -> Result<(), String> {
    if let Some(line_no) = dst_line.take() {
        if block_tags.is_empty() {
            return Err(format!(
                "`@DST`-tagged scenario at `{}:{line_no}` lacks a valid `@TAG` scenario ID",
                file.display()
            ));
        }
        let loc = format!("{}:{line_no}", file.display());
        for tag in block_tags.drain(..) {
            dst_declared.entry(tag).or_insert_with(|| loc.clone());
        }
    } else {
        block_tags.clear();
    }
    Ok(())
}

fn collect_declared_feature_tags(
    repo_root: &Path,
) -> Result<(ScenarioTagLocations, ScenarioTagLocations), String> {
    let features_dir = repo_root.join("spec/features");
    let mut feature_files = Vec::new();
    collect_files(&features_dir, &mut feature_files)?;
    feature_files.sort();

    let mut declared: BTreeMap<ScenarioTag, String> = BTreeMap::new();
    let mut dst_declared: BTreeMap<ScenarioTag, String> = BTreeMap::new();
    for file in feature_files {
        if file.extension().and_then(|e| e.to_str()) != Some("feature") {
            continue;
        }
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let mut pending_dst_line: Option<usize> = None;
        let mut pending_block_tags: Vec<ScenarioTag> = Vec::new();
        for (line_idx, line) in content.lines().enumerate() {
            if !line.trim_start().starts_with('@') {
                flush_dst_tag_block(
                    &file,
                    &mut pending_dst_line,
                    &mut pending_block_tags,
                    &mut dst_declared,
                )?;
                continue;
            }
            let line_no = line_idx + 1;
            if line_has_dst_tag(line) {
                pending_dst_line.get_or_insert(line_no);
            }
            for tag in extract_scenario_tags_typed(line) {
                let loc = format!("{}:{line_no}", file.display());
                if let Some(prev_loc) = declared.insert(tag.clone(), loc.clone()) {
                    return Err(format!(
                        "duplicate Gherkin scenario tag `{tag}` declared at `{loc}` (previously at `{prev_loc}`)"
                    ));
                }
                pending_block_tags.push(tag);
            }
        }
        flush_dst_tag_block(
            &file,
            &mut pending_dst_line,
            &mut pending_block_tags,
            &mut dst_declared,
        )?;
    }

    Ok((declared, dst_declared))
}

/// Enforce strict bidirectional `@TAG` parity between `spec/features/*.feature`
/// and executable Rust tests (`#[test]` or `proptest!`) under `crates/` and `apps/`,
/// plus mechanical `@DST` oracle linkage to `crates/symbiote-sim/`:
///
/// - No duplicate `@TAG` declarations across `spec/features/*.feature`.
/// - Every declared `@TAG` must be bound on/above or inside an executable
///   `#[test]` function or `proptest!` test invocation in `crates/` or `apps/`
///   (stray file-header comments or non-test helpers do not satisfy binding).
/// - Every `@TAG` referenced anywhere in `crates/` or `apps/` must exist in
///   `spec/features/*.feature`.
/// - Every `@DST`-tagged scenario must carry a valid `@TAG` scenario ID and be
///   bound to an executable `#[test]` or `proptest!` oracle inside
///   `crates/symbiote-sim/`.
pub(crate) fn check_gherkin_scenario_tag_parity(repo_root: &Path) -> Result<(), String> {
    let (declared, dst_declared) = collect_declared_feature_tags(repo_root)?;

    let sim_dir = repo_root.join("crates/symbiote-sim");
    let mut referenced_anywhere: BTreeMap<ScenarioTag, String> = BTreeMap::new();
    let mut bound_executable: BTreeMap<ScenarioTag, String> = BTreeMap::new();
    let mut sim_referenced_anywhere: BTreeMap<ScenarioTag, String> = BTreeMap::new();
    let mut sim_bound_executable: BTreeMap<ScenarioTag, String> = BTreeMap::new();
    for root in ["crates", "apps"] {
        let mut rs_files = Vec::new();
        collect_files(&repo_root.join(root), &mut rs_files)?;
        rs_files.sort();
        for file in rs_files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let in_sim = file.starts_with(&sim_dir);
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            let mut file_tags: Vec<(usize, ScenarioTag)> = Vec::new();
            for (line_idx, line) in content.lines().enumerate() {
                for tag in extract_scenario_tags_typed(line) {
                    let line_no = line_idx + 1;
                    let loc = format!("{}:{line_no}", file.display());
                    referenced_anywhere.entry(tag.clone()).or_insert_with(|| loc.clone());
                    if in_sim {
                        sim_referenced_anywhere.entry(tag.clone()).or_insert(loc);
                    }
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
                    bound_executable.entry(tag.clone()).or_insert_with(|| loc.clone());
                    if in_sim {
                        sim_bound_executable.entry(tag).or_insert(loc);
                    }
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

    for (tag, decl_loc) in &dst_declared {
        if !sim_bound_executable.contains_key(tag) {
            if let Some(non_exec_loc) = sim_referenced_anywhere.get(tag) {
                return Err(format!(
                    "unbound `@DST` scenario tag `{tag}` declared at `{decl_loc}` only appears outside executable `#[test]` / `proptest!` items in `crates/symbiote-sim/` (e.g. `{non_exec_loc}`)"
                ));
            }
            return Err(format!(
                "unbound `@DST` scenario tag `{tag}` declared at `{decl_loc}` has no executable `#[test]` or `proptest!` oracle binding in `crates/symbiote-sim/`"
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

pub(super) fn extend_upward_preceding_comments(lines: &[&str], first_line: usize) -> usize {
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

/// Extract validated [`ScenarioTag`] values (`@[A-Z]+-[0-9]+`) from a line,
/// ignoring email-like or identifier-embedded occurrences.
fn extract_scenario_tags_typed(line: &str) -> Vec<ScenarioTag> {
    let bytes = line.as_bytes();
    let mut tags = Vec::new();
    for m in SCENARIO_TAG_RE.find_iter(line) {
        let start = m.start();
        let end = m.end();
        let prev_ok =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let next_ok = end == bytes.len()
            || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-');
        if prev_ok && next_ok {
            tags.extend(ScenarioTag::parse_tag(m.as_str()).ok());
        }
    }
    tags
}

/// Extract `@[A-Z]+-[0-9]+` scenario tags as canonical strings for tests.
#[cfg(test)]
pub(super) fn extract_scenario_tags(line: &str) -> Vec<String> {
    extract_scenario_tags_typed(line).into_iter().map(|tag| tag.to_string()).collect()
}

/// Enforce contract-level Gherkin steps across `spec/features/*.feature` by
/// rejecting Rust `Type::path` separators (`::`), test-double prefixes
/// (`Fake`, `InMemory`, `Scripted`, `Deterministic`), Rust `SCREAMING_SNAKE_CASE`
/// constants, and Rust crate names (such as `serde_json`) on step lines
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
pub(super) fn extract_gherkin_step_text(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    for &keyword in GherkinStepKeyword::members() {
        if let Some(rest) = trimmed.strip_prefix(keyword.as_str())
            && rest.as_bytes().first().is_some_and(|b| matches!(b, b' ' | b'\t'))
        {
            return Some(rest.trim_start());
        }
    }
    None
}

/// Detect Rust path separators (`::`), forbidden test-double prefixes,
/// `SCREAMING_SNAKE_CASE` constants, or Rust crate names in one Gherkin step
/// line.
pub(super) fn find_gherkin_implementation_leakage_in_step(step_text: &str) -> Option<String> {
    if step_text.contains("::") {
        return Some("Rust path separator `::`".to_owned());
    }

    for m in ASCII_IDENT_RE.find_iter(step_text) {
        let token = m.as_str();
        if let Some(prefix) = FORBIDDEN_TEST_DOUBLE_PREFIX_RE.find(token) {
            return Some(format!(
                "test-double identifier `{token}` with forbidden prefix `{}`",
                prefix.as_str()
            ));
        }
        if FORBIDDEN_SCREAMING_SNAKE_RE.is_match(token) {
            return Some(format!("Rust SCREAMING_SNAKE_CASE constant `{token}`"));
        }
        if FORBIDDEN_RUST_CRATE_NAMES.contains(&token) {
            return Some(format!("Rust crate name `{token}`"));
        }
    }

    None
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/gherkin.rs"]
mod proptests;
