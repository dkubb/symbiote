//! Test layout ratchets: `mod tests` before `mod proptests` ordering and
//! external `tests/{unit,integration,property}/` layout enforcement.

use std::fs;
use std::path::Path;

use syn::visit::{self, Visit};

use crate::collect_files;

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
            let violation = check_tests_before_proptests_in_source(&content).map_err(|err| {
                format!("failed to parse `{}` for RTI module ordering check: {err}", file.display())
            })?;
            if let Some((proptests_line, tests_line)) = violation {
                return Err(format!(
                    "RTI module ordering violation in `{}`: `mod proptests` (line {proptests_line}) appears before `mod tests` (line {tests_line})",
                    file.display(),
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn check_tests_before_proptests_in_source(
    source: &str,
) -> Result<Option<(usize, usize)>, String> {
    struct ModOrderVisitor {
        violation: Option<(usize, usize)>,
    }

    impl ModOrderVisitor {
        fn check_mod_order<'a>(&mut self, items: impl IntoIterator<Item = &'a syn::Item>) {
            let mut proptests_line: Option<usize> = None;
            for item in items {
                if self.violation.is_some() {
                    return;
                }
                if let syn::Item::Mod(item_mod) = item {
                    let name = unraw_ident(&item_mod.ident);
                    let line = item_mod.ident.span().start().line;
                    match name.as_str() {
                        "proptests" => {
                            if proptests_line.is_none() {
                                proptests_line = Some(line);
                            }
                        }
                        "tests" => {
                            if let Some(prop_line) = proptests_line {
                                self.violation = Some((prop_line, line));
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                self.visit_item(item);
            }
        }
    }

    impl<'ast> Visit<'ast> for ModOrderVisitor {
        fn visit_file(&mut self, node: &'ast syn::File) {
            self.check_mod_order(&node.items);
        }

        fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
            if let Some((_, items)) = &node.content {
                self.check_mod_order(items);
            }
        }

        fn visit_block(&mut self, node: &'ast syn::Block) {
            let mut proptests_line: Option<usize> = None;
            for stmt in &node.stmts {
                if self.violation.is_some() {
                    return;
                }
                if let syn::Stmt::Item(syn::Item::Mod(item_mod)) = stmt {
                    let name = unraw_ident(&item_mod.ident);
                    let line = item_mod.ident.span().start().line;
                    match name.as_str() {
                        "proptests" => {
                            if proptests_line.is_none() {
                                proptests_line = Some(line);
                            }
                        }
                        "tests" => {
                            if let Some(prop_line) = proptests_line {
                                self.violation = Some((prop_line, line));
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                self.visit_stmt(stmt);
            }
        }
    }

    let parsed = syn::parse_file(source).map_err(|err| format!("invalid Rust syntax: {err}"))?;
    let mut visitor = ModOrderVisitor { violation: None };
    visitor.visit_file(&parsed);
    Ok(visitor.violation)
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
        for entry in crate::read_dir_entries(&dir)? {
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
            let mut flat_rs = Vec::new();
            for entry in crate::read_dir_entries(&tests_dir)? {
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

/// Enforce clean module isolation for `proptest!` across `crates/`, `apps/`,
/// and `xtask/` so fixed-suite (`not test(/(^|::)proptests::/)`) and
/// property-suite (`test(/(^|::)proptests::/)`) coverage runs partition all
/// tests without substring ambiguity:
/// 1. Every out-of-line `#[path = "...tests/property/..."]` declaration must
///    name the module `proptests`.
/// 2. No out-of-line `#[path = "...tests/unit/..."]` declaration may name the
///    module `proptests`, and no file under `tests/unit/` may define
///    `mod proptests`.
/// 3. Every `proptest!` macro invocation outside `tests/property/` must live
///    lexically inside `mod proptests { ... }`.
pub(crate) fn check_proptest_module_isolation(repo_root: &Path) -> Result<(), String> {
    for root in ["crates", "apps", "xtask"] {
        let mut files = Vec::new();
        collect_files(&repo_root.join(root), &mut files)?;
        files.sort();
        for file in files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = file.strip_prefix(repo_root).unwrap_or(&file);
            let in_property_file = path_has_adjacent_components(rel, "tests", "property");
            let in_unit_file = path_has_adjacent_components(rel, "tests", "unit");
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            check_proptest_module_isolation_in_source(
                &file,
                &content,
                in_property_file,
                in_unit_file,
            )?;
        }
    }
    Ok(())
}

fn path_has_adjacent_components(path: &Path, first: &str, second: &str) -> bool {
    let mut prev_matched = false;
    for component in path.components() {
        let name = component.as_os_str();
        if prev_matched && name == second {
            return true;
        }
        prev_matched = name == first;
    }
    false
}

fn check_proptest_module_isolation_in_source(
    file: &Path,
    content: &str,
    in_property_file: bool,
    in_unit_file: bool,
) -> Result<(), String> {
    struct ProptestIsolationVisitor<'a> {
        file: &'a Path,
        in_property_file: bool,
        in_unit_file: bool,
        proptests_mod_depth: usize,
        violation: Option<String>,
    }

    impl<'ast> Visit<'ast> for ProptestIsolationVisitor<'_> {
        fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
            if self.violation.is_some() {
                return;
            }
            let mod_name = unraw_ident(&node.ident);
            let line = node.ident.span().start().line;
            if node.content.is_none() {
                if let Some(path_val) = extract_mod_path_attr(&node.attrs) {
                    if path_val.contains("tests/property/") && mod_name != "proptests" {
                        self.violation = Some(format!(
                            "out-of-line property test module `mod {mod_name};` in `{}:{line}` points to `{path_val}`: declare it as `mod proptests;`",
                            self.file.display(),
                        ));
                        return;
                    }
                    if path_val.contains("tests/unit/") && mod_name == "proptests" {
                        self.violation = Some(format!(
                            "out-of-line unit test module `mod proptests;` in `{}:{line}` points to `{path_val}`: unit test modules must not use `mod proptests`",
                            self.file.display(),
                        ));
                        return;
                    }
                }
                return;
            }
            let entered_proptests = mod_name == "proptests";
            if entered_proptests && self.in_unit_file {
                self.violation = Some(format!(
                    "`mod proptests` in unit test file `{}:{line}` violates per-suite test isolation: move property tests under `tests/property/`",
                    self.file.display(),
                ));
                return;
            }
            if entered_proptests {
                self.proptests_mod_depth += 1;
            }
            visit::visit_item_mod(self, node);
            if entered_proptests {
                self.proptests_mod_depth -= 1;
            }
        }

        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            if self.violation.is_some() {
                return;
            }
            let is_proptest = node
                .path
                .segments
                .iter()
                .rev()
                .take(1)
                .any(|seg| unraw_ident(&seg.ident) == "proptest");
            if is_proptest && !self.in_property_file && self.proptests_mod_depth == 0 {
                let line = node.bang_token.span.start().line;
                self.violation = Some(format!(
                    "`proptest!` in `{}:{line}` must live under `tests/property/` or inside `mod proptests {{ ... }}` so fixed and property coverage suites partition cleanly",
                    self.file.display(),
                ));
            }
        }
    }

    let parsed = syn::parse_file(content).map_err(|err| {
        format!("failed to parse `{}` for proptest module isolation check: {err}", file.display())
    })?;
    let mut visitor = ProptestIsolationVisitor {
        file,
        in_property_file,
        in_unit_file,
        proptests_mod_depth: 0,
        violation: None,
    };
    visitor.visit_file(&parsed);
    if let Some(err) = visitor.violation {
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/test_layout.rs"]
mod proptests;
