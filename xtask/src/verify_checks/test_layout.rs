//! Test layout ratchets: `mod tests` before `mod proptests` ordering and
//! external `tests/{unit,integration,property}/` layout enforcement.

use std::fs;
use std::path::Path;

use syn::visit::{self, Visit};

use crate::collect_files;

use super::rust_lexer::{is_ident_start, try_skip_comment, try_skip_literal_or_raw_ident};
use super::syn_helpers::{extract_mod_path_attr, unraw_ident};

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

pub(super) fn check_tests_before_proptests_in_source(source: &str) -> Result<(), (usize, usize)> {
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

/// Enforce the workspace-wide external test layout (`gates.md` §4):
/// 1. `src/**/*.rs` files under `crates/`, `apps/`, and `xtask/` must not carry
///    inline `mod tests { ... }` or `mod proptests { ... }` bodies; unit and
///    property suites must live under `tests/unit/` and `tests/property/` and
///    be linked via `#[path = "../tests/{unit,property}/..."]`.
/// 2. Out-of-line `#[path = ".../tests/..."]` modules must stack `#[cfg(test)]`
///    separately rather than combining `#[cfg(all(test, ...))]`, so
///    `cargo-verus-mutants` recognizes them as test-only modules.
/// 3. Package `tests/` roots must not hold flat `tests/*.rs` files; integration
///    tests must live under `tests/integration/*.rs`.
pub(crate) fn check_external_test_layout(repo_root: &Path) -> Result<(), String> {
    let mut pkg_dirs = Vec::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir)
            .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read entry: {err}"))?;
            if entry.path().is_dir() {
                pkg_dirs.push(entry.path());
            }
        }
    }
    let xtask_dir = repo_root.join("xtask");
    if xtask_dir.is_dir() {
        pkg_dirs.push(xtask_dir);
    }
    pkg_dirs.sort();

    for pkg_dir in pkg_dirs {
        let src_dir = pkg_dir.join("src");
        if src_dir.is_dir() {
            let mut src_files = Vec::new();
            collect_files(&src_dir, &mut src_files)?;
            src_files.sort();
            for file in src_files {
                if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let content = fs::read_to_string(&file)
                    .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
                check_external_test_layout_in_source(&file, &content)?;
            }
        }

        let tests_dir = pkg_dir.join("tests");
        if tests_dir.is_dir() {
            let entries = fs::read_dir(&tests_dir)
                .map_err(|err| format!("failed to read `{}`: {err}", tests_dir.display()))?;
            let mut flat_rs = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|err| format!("failed to read entry: {err}"))?;
                let path = entry.path();
                if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    flat_rs.push(path);
                }
            }
            flat_rs.sort();
            if let Some(first) = flat_rs.first() {
                return Err(format!(
                    "flat integration test `{}` violates layered test layout: move it under `tests/integration/` and declare `[[test]]` in `Cargo.toml`",
                    first.display(),
                ));
            }
        }
    }

    Ok(())
}

fn check_external_test_layout_in_source(file: &Path, content: &str) -> Result<(), String> {
    struct TestLayoutVisitor<'a> {
        file: &'a Path,
        violation: Option<String>,
    }
    impl<'ast> Visit<'ast> for TestLayoutVisitor<'_> {
        fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
            if self.violation.is_some() {
                return;
            }
            let mod_name = unraw_ident(&node.ident);
            let line = node.ident.span().start().line;
            if node.content.is_some() && matches!(mod_name.as_str(), "tests" | "proptests") {
                self.violation = Some(format!(
                    "inline `mod {mod_name} {{ ... }}` in `{}:{line}` violates external test layout: extract to `tests/{{unit,property}}/` and link via `#[path = \"../tests/...\"]`",
                    self.file.display(),
                ));
                return;
            }
            if node.content.is_none()
                && let Some(path_val) = extract_mod_path_attr(&node.attrs)
                && (path_val.contains("/tests/") || path_val.starts_with("tests/"))
                && has_combined_cfg_all_test(&node.attrs)
            {
                self.violation = Some(format!(
                    "out-of-line test module `mod {mod_name};` in `{}:{line}` uses combined `#[cfg(all(test, ...))]`: stack `#[cfg(test)]` separately from `#[cfg(...)]` so mutation tooling skips `../tests/`",
                    self.file.display(),
                ));
                return;
            }
            visit::visit_item_mod(self, node);
        }
    }
    let parsed = syn::parse_file(content).map_err(|err| {
        format!("failed to parse `{}` for test-layout check: {err}", file.display())
    })?;
    let mut visitor = TestLayoutVisitor { file, violation: None };
    visitor.visit_file(&parsed);
    if let Some(err) = visitor.violation {
        return Err(err);
    }
    Ok(())
}

fn has_combined_cfg_all_test(attrs: &[syn::Attribute]) -> bool {
    for attr in attrs {
        let segs: Vec<String> =
            attr.meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if segs.len() != 1 || segs[0] != "cfg" {
            continue;
        }
        let syn::Meta::List(list) = &attr.meta else {
            continue;
        };
        let mut found_all_test = false;
        drop(list.parse_nested_meta(|meta| {
            if meta.path.is_ident("all") {
                drop(meta.parse_nested_meta(|inner| {
                    if inner.path.is_ident("test") {
                        found_all_test = true;
                    }
                    Ok(())
                }));
            }
            Ok(())
        }));
        if found_all_test {
            return true;
        }
    }
    false
}
