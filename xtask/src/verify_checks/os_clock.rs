//! AST hygiene ratchet banning direct OS clock and sleep calls in production
//! library crates outside `crates/symbiote-runtime/src/clock.rs`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use syn::visit::{self, Visit};

use crate::collect_files;

use super::cfg_resolver::{has_cfg_test_attr, item_is_cfg_test};
use super::syn_helpers::{collect_item_use_bindings, unraw_ident};
use super::workspace::discover_package_dirs;

const ALLOWED_OS_CLOCK_FILE: &str = "crates/symbiote-runtime/src/clock.rs";

/// Ban direct `std::time::Instant::now`, `std::time::SystemTime::now`, and
/// `std::thread::sleep` references in production library code (`crates/*/src/**`)
/// outside `crates/symbiote-runtime/src/clock.rs`.
pub(crate) fn check_no_direct_os_clock_or_sleep(repo_root: &Path) -> Result<(), String> {
    let crates_dir = repo_root.join("crates");
    let packages = discover_package_dirs(&crates_dir)?;
    for (_, pkg_dir) in packages {
        let src_dir = pkg_dir.join("src");
        if !src_dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        collect_files(&src_dir, &mut files)?;
        files.sort();
        for file in files {
            if file.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let rel =
                file.strip_prefix(repo_root).unwrap_or(&file).to_string_lossy().replace('\\', "/");
            if rel == ALLOWED_OS_CLOCK_FILE {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            if let Some((symbol, line)) =
                find_direct_os_clock_or_sleep(&content).map_err(|err| {
                    format!(
                        "failed to parse `{}` for direct OS clock/sleep check: {err}",
                        file.display()
                    )
                })?
            {
                return Err(format!(
                    "forbidden direct OS clock/sleep `{symbol}` found in `{rel}:{line}` (inject `ClockPort` instead; only `{ALLOWED_OS_CLOCK_FILE}` may call OS clock/sleep APIs)",
                ));
            }
        }
    }
    Ok(())
}

#[derive(Default, Clone)]
struct OsClockImportScope {
    instants: BTreeSet<String>,
    system_times: BTreeSet<String>,
    thread_modules: BTreeSet<String>,
    sleeps: BTreeSet<String>,
}

impl OsClockImportScope {
    fn ingest_items<'a>(&mut self, items: impl IntoIterator<Item = &'a syn::Item>) {
        let bindings =
            collect_item_use_bindings(items.into_iter().filter(|i| !item_is_cfg_test(i)));
        for binding in bindings {
            let path: Vec<&str> = binding.path.iter().map(String::as_str).collect();
            match (path.as_slice(), binding.local_name.as_deref()) {
                (["std", "time", "Instant"], Some(local)) => {
                    let _ = self.instants.insert(local.to_owned());
                }
                (["std", "time", "SystemTime"], Some(local)) => {
                    let _ = self.system_times.insert(local.to_owned());
                }
                (["std", "thread"], Some(local)) => {
                    let _ = self.thread_modules.insert(local.to_owned());
                }
                (["std", "thread", "sleep"], Some(local)) => {
                    let _ = self.sleeps.insert(local.to_owned());
                }
                (["std", "thread"], None) => {
                    let _ = self.sleeps.insert("sleep".to_owned());
                }
                _ => {}
            }
        }
    }

    fn classify_path(&self, path: &syn::Path) -> Option<&'static str> {
        let segments: Vec<String> =
            path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        match segments.as_slice() {
            [single] => self.sleeps.contains(single).then_some("thread::sleep"),
            [.., prev, last] if last == "now" => {
                if prev == "Instant" || self.instants.contains(prev) {
                    Some("Instant::now")
                } else if prev == "SystemTime" || self.system_times.contains(prev) {
                    Some("SystemTime::now")
                } else {
                    None
                }
            }
            [.., prev, last]
                if last == "sleep" && (prev == "thread" || self.thread_modules.contains(prev)) =>
            {
                Some("thread::sleep")
            }
            _ => None,
        }
    }
}

struct OsClockVisitor {
    scope: OsClockImportScope,
    violation: Option<(&'static str, usize)>,
}

impl<'ast> Visit<'ast> for OsClockVisitor {
    fn visit_item(&mut self, node: &'ast syn::Item) {
        if self.violation.is_some() || item_is_cfg_test(node) {
            return;
        }
        if let syn::Item::Mod(item_mod) = node {
            if let Some((_, items)) = &item_mod.content {
                let saved = self.scope.clone();
                self.scope.ingest_items(items);
                for item in items {
                    self.visit_item(item);
                }
                self.scope = saved;
            }
            return;
        }
        visit::visit_item(self, node);
    }

    fn visit_impl_item(&mut self, node: &'ast syn::ImplItem) {
        if self.violation.is_some() || impl_item_is_cfg_test(node) {
            return;
        }
        visit::visit_impl_item(self, node);
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        if self.violation.is_some() {
            return;
        }
        let saved = self.scope.clone();
        self.scope.ingest_items(node.stmts.iter().filter_map(|stmt| match stmt {
            syn::Stmt::Item(item) => Some(item),
            _ => None,
        }));
        for stmt in &node.stmts {
            if stmt_is_cfg_test(stmt) {
                continue;
            }
            self.visit_stmt(stmt);
        }
        self.scope = saved;
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        if self.violation.is_some() || has_cfg_test_attr(&node.attrs) {
            return;
        }
        if let Some(symbol) = self.scope.classify_path(&node.path) {
            let line = node.path.segments.last().map_or(1, |seg| seg.ident.span().start().line);
            self.violation = Some((symbol, line));
        }
    }
}

fn impl_item_is_cfg_test(item: &syn::ImplItem) -> bool {
    match item {
        syn::ImplItem::Fn(func) => has_cfg_test_attr(&func.attrs),
        syn::ImplItem::Const(item_const) => has_cfg_test_attr(&item_const.attrs),
        syn::ImplItem::Type(item_type) => has_cfg_test_attr(&item_type.attrs),
        syn::ImplItem::Macro(item_macro) => has_cfg_test_attr(&item_macro.attrs),
        _ => false,
    }
}

fn stmt_is_cfg_test(stmt: &syn::Stmt) -> bool {
    match stmt {
        syn::Stmt::Local(local) => has_cfg_test_attr(&local.attrs),
        syn::Stmt::Item(item) => item_is_cfg_test(item),
        syn::Stmt::Macro(stmt_macro) => has_cfg_test_attr(&stmt_macro.attrs),
        syn::Stmt::Expr(_, _) => false,
    }
}

pub(super) fn find_direct_os_clock_or_sleep(
    source: &str,
) -> Result<Option<(&'static str, usize)>, String> {
    let parsed = syn::parse_file(source).map_err(|err| format!("invalid Rust syntax: {err}"))?;
    let mut scope = OsClockImportScope::default();
    scope.ingest_items(&parsed.items);
    let mut visitor = OsClockVisitor { scope, violation: None };
    visitor.visit_file(&parsed);
    Ok(visitor.violation)
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/os_clock.rs"]
mod proptests;
