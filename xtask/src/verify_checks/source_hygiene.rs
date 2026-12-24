//! Source hygiene ratchets: personal-path leaks, snapshot error swallowing,
//! and oracle fingerprint sorting checks.

use std::fs;
use std::path::Path;

use syn::visit::{self, Visit};

use crate::collect_files;

use super::syn_helpers::unraw_ident;

/// Forbidden personal filesystem prefixes constructed via `concat!` so this
/// detector file itself stays free of literal personal-path substrings.
const FORBIDDEN_PERSONAL_PATH_PREFIXES: &[&str] =
    &[concat!("/", "Users", "/"), concat!("/", "home", "/")];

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

pub(super) fn find_personal_path_in_line(line: &str) -> Option<&'static str> {
    FORBIDDEN_PERSONAL_PATH_PREFIXES.iter().copied().find(|prefix| line.contains(prefix))
}

/// Ban `.load_snapshot().unwrap_or_default()` (and `.ok().unwrap_or*` /
/// `.unwrap_or*` variants) across `crates/` and `apps/` so storage read errors
/// are never silently replaced with an empty snapshot.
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
            let found = find_load_snapshot_unwrap_or_default(&content).map_err(|err| {
                format!("failed to parse `{}` for load_snapshot check: {err}", file.display())
            })?;
            if let Some(line_num) = found {
                return Err(format!(
                    "forbidden `.load_snapshot().unwrap_or_default()` found in `{}:{line_num}`",
                    file.display(),
                ));
            }
        }
    }
    Ok(())
}

fn peel_parens_and_groups(mut expr: &syn::Expr) -> &syn::Expr {
    loop {
        match expr {
            syn::Expr::Paren(paren) => expr = &paren.expr,
            syn::Expr::Group(group) => expr = &group.expr,
            _ => return expr,
        }
    }
}

pub(super) fn find_load_snapshot_unwrap_or_default(source: &str) -> Result<Option<usize>, String> {
    struct LoadSnapshotFallbackVisitor {
        violation_line: Option<usize>,
    }

    impl<'ast> Visit<'ast> for LoadSnapshotFallbackVisitor {
        fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
            if self.violation_line.is_some() {
                return;
            }
            let outer_method = unraw_ident(&node.method);
            if matches!(outer_method.as_str(), "unwrap_or_default" | "unwrap_or" | "unwrap_or_else")
            {
                let mut receiver = peel_parens_and_groups(&node.receiver);
                if let syn::Expr::MethodCall(ok_call) = receiver
                    && unraw_ident(&ok_call.method) == "ok"
                    && ok_call.args.is_empty()
                {
                    receiver = peel_parens_and_groups(&ok_call.receiver);
                }
                if let syn::Expr::MethodCall(load_call) = receiver
                    && unraw_ident(&load_call.method) == "load_snapshot"
                    && load_call.args.is_empty()
                {
                    self.violation_line = Some(load_call.method.span().start().line);
                    return;
                }
            }
            visit::visit_expr_method_call(self, node);
        }
    }

    let parsed = syn::parse_file(source).map_err(|err| format!("invalid Rust syntax: {err}"))?;
    let mut visitor = LoadSnapshotFallbackVisitor { violation_line: None };
    visitor.visit_file(&parsed);
    Ok(visitor.violation_line)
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

fn is_state_fingerprint_self_ty(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Path(type_path) => type_path
            .path
            .segments
            .last()
            .is_some_and(|seg| unraw_ident(&seg.ident) == "StateFingerprint"),
        syn::Type::Group(group) => is_state_fingerprint_self_ty(&group.elem),
        syn::Type::Paren(paren) => is_state_fingerprint_self_ty(&paren.elem),
        _ => false,
    }
}

pub(super) fn check_no_oracle_fingerprint_sort_in_source(source: &str) -> Result<(), String> {
    const FORBIDDEN_SORT_METHODS: &[&str] = &[
        "sort",
        "sort_by",
        "sort_by_key",
        "sort_by_cached_key",
        "sort_unstable",
        "sort_unstable_by",
        "sort_unstable_by_key",
    ];

    struct SortCallVisitor {
        violation: Option<(String, usize)>,
    }

    impl<'ast> Visit<'ast> for SortCallVisitor {
        fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
            if self.violation.is_some() {
                return;
            }
            let method = unraw_ident(&node.method);
            if FORBIDDEN_SORT_METHODS.contains(&method.as_str()) {
                self.violation = Some((method, node.method.span().start().line));
                return;
            }
            visit::visit_expr_method_call(self, node);
        }
    }

    struct StateFingerprintVisitor {
        found_from_view: bool,
        violation: Option<(String, usize)>,
    }

    impl<'ast> Visit<'ast> for StateFingerprintVisitor {
        fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
            if self.violation.is_some() {
                return;
            }
            if node.trait_.is_none() && is_state_fingerprint_self_ty(&node.self_ty) {
                for item in &node.items {
                    if let syn::ImplItem::Fn(method) = item
                        && unraw_ident(&method.sig.ident) == "from_view"
                    {
                        self.found_from_view = true;
                        let mut sort_visitor = SortCallVisitor { violation: None };
                        sort_visitor.visit_block(&method.block);
                        if let Some(violation) = sort_visitor.violation {
                            self.violation = Some(violation);
                            return;
                        }
                    }
                }
            }
            visit::visit_item_impl(self, node);
        }
    }

    let parsed = syn::parse_file(source).map_err(|err| format!("invalid Rust syntax: {err}"))?;
    let mut visitor = StateFingerprintVisitor { found_from_view: false, violation: None };
    visitor.visit_file(&parsed);
    if let Some((method, line)) = visitor.violation {
        return Err(format!(
            "forbidden `.{method}()` inside `StateFingerprint::from_view` at line {line}"
        ));
    }
    if !visitor.found_from_view {
        return Err("could not locate `impl StateFingerprint { fn from_view }`".to_owned());
    }
    Ok(())
}

/// Ban direct `/bin/kill` or `/bin/ps` `Command::new` invocations and unbounded
/// `.output()`, `.wait_with_output()`, or `Command::new(...)...status()` calls
/// in production source files under `crates/*/src/` and `apps/*/src/`.
///
/// All OS process helpers must run through bounded timeout + output-cap helpers
/// (e.g. `symbiote_adapter_cli::runner::helper::ask`).
pub(crate) fn check_no_unbounded_process_helpers(repo_root: &Path) -> Result<(), String> {
    for root in ["crates", "apps"] {
        let mut files = Vec::new();
        collect_files(&repo_root.join(root), &mut files)?;
        files.sort();
        for file in files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = file.strip_prefix(repo_root).unwrap_or(&file);
            let is_prod_src = rel.components().any(|component| component.as_os_str() == "src");
            if !is_prod_src {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            if let Some((reason, line_num)) =
                find_unbounded_process_helper(&content).map_err(|err| {
                    format!(
                        "failed to parse `{}` for unbounded process helper check: {err}",
                        file.display()
                    )
                })?
            {
                return Err(format!(
                    "forbidden unbounded process helper ({reason}) found in `{}:{line_num}`",
                    file.display(),
                ));
            }
        }
    }
    Ok(())
}

fn is_command_new_call(expr: &syn::Expr) -> Option<&syn::ExprCall> {
    let syn::Expr::Call(call) = peel_parens_and_groups(expr) else {
        return None;
    };
    let syn::Expr::Path(expr_path) = peel_parens_and_groups(&call.func) else {
        return None;
    };
    let segments: Vec<String> =
        expr_path.path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    if segments.len() >= 2
        && segments[segments.len() - 2] == "Command"
        && segments[segments.len() - 1] == "new"
    {
        Some(call)
    } else {
        None
    }
}

fn is_rooted_at_command_new(mut expr: &syn::Expr) -> bool {
    loop {
        expr = peel_parens_and_groups(expr);
        if is_command_new_call(expr).is_some() {
            return true;
        }
        if let syn::Expr::MethodCall(call) = expr {
            expr = &call.receiver;
        } else {
            return false;
        }
    }
}

fn first_string_arg(call: &syn::ExprCall) -> Option<String> {
    let arg = call.args.first()?;
    if let syn::Expr::Lit(expr_lit) = peel_parens_and_groups(arg)
        && let syn::Lit::Str(lit_str) = &expr_lit.lit
    {
        return Some(lit_str.value());
    }
    None
}

pub(super) fn find_unbounded_process_helper(
    source: &str,
) -> Result<Option<(String, usize)>, String> {
    const FORBIDDEN_DIRECT_HELPERS: &[&str] = &["/bin/kill", "/bin/ps"];

    struct UnboundedProcessHelperVisitor {
        violation: Option<(String, usize)>,
    }

    impl<'ast> Visit<'ast> for UnboundedProcessHelperVisitor {
        fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
            if self.violation.is_some() {
                return;
            }
            if let Some(call) = is_command_new_call(&syn::Expr::Call(node.clone()))
                && let Some(program) = first_string_arg(call)
                && FORBIDDEN_DIRECT_HELPERS.contains(&program.as_str())
            {
                let line = call.func.span().start().line;
                self.violation = Some((format!("direct `Command::new(\"{program}\")`"), line));
                return;
            }
            visit::visit_expr_call(self, node);
        }

        fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
            if self.violation.is_some() {
                return;
            }
            let method = unraw_ident(&node.method);
            if node.args.is_empty() && matches!(method.as_str(), "output" | "wait_with_output") {
                self.violation = Some((format!("`.{method}()`"), node.method.span().start().line));
                return;
            }
            if node.args.is_empty()
                && method == "status"
                && is_rooted_at_command_new(&node.receiver)
            {
                self.violation = Some((
                    "`Command::new(...)...status()`".to_owned(),
                    node.method.span().start().line,
                ));
                return;
            }
            visit::visit_expr_method_call(self, node);
        }
    }

    use syn::spanned::Spanned as _;

    let parsed = syn::parse_file(source).map_err(|err| format!("invalid Rust syntax: {err}"))?;
    let mut visitor = UnboundedProcessHelperVisitor { violation: None };
    visitor.visit_file(&parsed);
    Ok(visitor.violation)
}
