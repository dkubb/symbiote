//! Gherkin feature `@TAG` parity and implementation-leakage checks.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};

use crate::collect_files;
use crate::domain::{GherkinStepKeyword, ScenarioTag};

use super::rust_lexer::is_ident_start;
use super::syn_helpers::unraw_ident;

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

    let mut declared: BTreeMap<ScenarioTag, String> = BTreeMap::new();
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
            for tag in extract_scenario_tags_typed(line) {
                let loc = format!("{}:{}", file.display(), line_idx + 1);
                if let Some(prev_loc) = declared.insert(tag.clone(), loc.clone()) {
                    return Err(format!(
                        "duplicate Gherkin scenario tag `{tag}` declared at `{loc}` (previously at `{prev_loc}`)"
                    ));
                }
            }
        }
    }

    let mut referenced_anywhere: BTreeMap<ScenarioTag, String> = BTreeMap::new();
    let mut bound_executable: BTreeMap<ScenarioTag, String> = BTreeMap::new();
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
            let mut file_tags: Vec<(usize, ScenarioTag)> = Vec::new();
            for (line_idx, line) in content.lines().enumerate() {
                for tag in extract_scenario_tags_typed(line) {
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

/// Extract validated [`ScenarioTag`] values (`@[A-Z]+-[0-9]+`) from a line,
/// ignoring email-like or identifier-embedded occurrences.
fn extract_scenario_tags_typed(line: &str) -> Vec<ScenarioTag> {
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
        if j > digits_start
            && next_ok
            && let Ok(tag) = ScenarioTag::parse_tag(&line[i..j])
        {
            tags.push(tag);
            i = j;
        } else {
            i += 1;
        }
    }

    tags
}

/// Extract `@[A-Z]+-[0-9]+` scenario tags as canonical strings for tests.
#[cfg(test)]
pub(super) fn extract_scenario_tags(line: &str) -> Vec<String> {
    extract_scenario_tags_typed(line).into_iter().map(|tag| tag.to_string()).collect()
}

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

/// Detect Rust path separators (`::`) or forbidden test-double prefixes in one
/// Gherkin step line.
pub(super) fn find_gherkin_implementation_leakage_in_step(step_text: &str) -> Option<String> {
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
