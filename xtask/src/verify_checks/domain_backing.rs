//! AST ratchet enforcing tightest fixed-width integer and `NonZero*` backing
//! types for numeric `#[verin::domain(min..=max)]` newtypes across `crates/`,
//! `apps/`, and `xtask/`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use syn::parse::Parser;
use syn::visit::{self, Visit};

use crate::collect_files;

use super::cfg_resolver::item_is_cfg_test;
use super::syn_helpers::{collect_item_use_bindings, unraw_ident};
use super::workspace::discover_package_dirs;

/// Single violation of the `#[verin::domain(min..=max)]` tightest backing rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DomainBackingViolation {
    pub(super) line: usize,
    pub(super) struct_name: String,
    pub(super) range: String,
    pub(super) actual: &'static str,
    pub(super) expected: &'static str,
}

/// Scan every production `.rs` source file under `crates/*/src`, `apps/*/src`,
/// and `xtask/src`, rejecting any `#[verin::domain(min..=max)]` integer newtype
/// whose backing integer is wider than necessary, uses pointer-sized
/// `usize`/`isize`/`NonZeroUsize`/`NonZeroIsize` where a fixed-width integer
/// fits, or uses a non-`NonZero*` backing when `0` is excluded by `min..=max`.
pub(crate) fn check_verin_domain_backing(repo_root: &Path) -> Result<(), String> {
    let src_roots = collect_domain_scan_src_roots(repo_root)?;
    for src_dir in src_roots {
        let mut files = Vec::new();
        collect_files(&src_dir, &mut files)?;
        files.sort();
        for file in files {
            if file.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let rel =
                file.strip_prefix(repo_root).unwrap_or(&file).to_string_lossy().replace('\\', "/");
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            let violations = find_verin_domain_backing_violations(&content).map_err(|err| {
                format!(
                    "failed to parse `{}` for verin domain backing check: {err}",
                    file.display()
                )
            })?;
            if let Some(first) = violations.into_iter().next() {
                return Err(format!(
                    "`{}` at `{rel}:{}` declares `#[verin::domain({})]` with backing `{}` instead of tightest `{}`",
                    first.struct_name, first.line, first.range, first.actual, first.expected
                ));
            }
        }
    }
    Ok(())
}

fn collect_domain_scan_src_roots(repo_root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut roots = Vec::new();
    for parent in ["crates", "apps"] {
        let dir = repo_root.join(parent);
        if dir.is_dir() {
            for (_, pkg_dir) in discover_package_dirs(&dir)? {
                let src_dir = pkg_dir.join("src");
                if src_dir.is_dir() {
                    roots.push(src_dir);
                }
            }
        }
    }
    let xtask_src = repo_root.join("xtask").join("src");
    if xtask_src.is_dir() {
        roots.push(xtask_src);
    }
    roots.sort();
    Ok(roots)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntBound {
    Neg(u128),
    NonNeg(u128),
}

impl IntBound {
    fn to_i128(self) -> Option<i128> {
        match self {
            Self::NonNeg(val) => i128::try_from(val).ok(),
            Self::Neg(mag) => {
                if mag == 1u128 << 127 {
                    Some(i128::MIN)
                } else {
                    i128::try_from(mag).ok().map(|v| -v)
                }
            }
        }
    }

    fn format_display(self) -> String {
        match self {
            Self::NonNeg(val) => val.to_string(),
            Self::Neg(mag) => format!("-{mag}"),
        }
    }
}

fn parse_int_bound(expr: &syn::Expr) -> Option<IntBound> {
    match expr {
        syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(lit), .. }) => {
            lit.base10_parse::<u128>().ok().map(IntBound::NonNeg)
        }
        syn::Expr::Unary(syn::ExprUnary { op: syn::UnOp::Neg(_), expr: inner, .. }) => {
            if let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(lit), .. }) = inner.as_ref() {
                let mag = lit.base10_parse::<u128>().ok()?;
                if mag == 0 { Some(IntBound::NonNeg(0)) } else { Some(IntBound::Neg(mag)) }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn expected_tightest_backing(min: IntBound, max: IntBound) -> Option<&'static str> {
    match (min, max) {
        (IntBound::NonNeg(lo), IntBound::NonNeg(hi)) if lo <= hi => {
            let nonzero = lo >= 1;
            let ty = if hi <= u128::from(u8::MAX) {
                if nonzero { "NonZeroU8" } else { "u8" }
            } else if hi <= u128::from(u16::MAX) {
                if nonzero { "NonZeroU16" } else { "u16" }
            } else if hi <= u128::from(u32::MAX) {
                if nonzero { "NonZeroU32" } else { "u32" }
            } else if hi <= u128::from(u64::MAX) {
                if nonzero { "NonZeroU64" } else { "u64" }
            } else if nonzero {
                "NonZeroU128"
            } else {
                "u128"
            };
            Some(ty)
        }
        _ => {
            let lo = min.to_i128()?;
            let hi = max.to_i128()?;
            if lo > hi {
                return None;
            }
            let nonzero = hi < 0;
            let ty = if lo >= i128::from(i8::MIN) && hi <= i128::from(i8::MAX) {
                if nonzero { "NonZeroI8" } else { "i8" }
            } else if lo >= i128::from(i16::MIN) && hi <= i128::from(i16::MAX) {
                if nonzero { "NonZeroI16" } else { "i16" }
            } else if lo >= i128::from(i32::MIN) && hi <= i128::from(i32::MAX) {
                if nonzero { "NonZeroI32" } else { "i32" }
            } else if lo >= i128::from(i64::MIN) && hi <= i128::from(i64::MAX) {
                if nonzero { "NonZeroI64" } else { "i64" }
            } else if nonzero {
                "NonZeroI128"
            } else {
                "i128"
            };
            Some(ty)
        }
    }
}

fn normalize_integer_backing_type(ty: &syn::Type) -> Option<&'static str> {
    let syn::Type::Path(type_path) = ty else {
        return None;
    };
    if type_path.qself.is_some() {
        return None;
    }
    type_path.path.segments.last().and_then(normalize_type_path_segment)
}

fn normalize_type_path_segment(last: &syn::PathSegment) -> Option<&'static str> {
    let ident = unraw_ident(&last.ident);
    if ident == "NonZero" {
        let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
            return None;
        };
        let syn::GenericArgument::Type(inner_ty) = args.args.first()? else {
            return None;
        };
        return match normalize_integer_backing_type(inner_ty)? {
            "u8" => Some("NonZeroU8"),
            "u16" => Some("NonZeroU16"),
            "u32" => Some("NonZeroU32"),
            "u64" => Some("NonZeroU64"),
            "u128" => Some("NonZeroU128"),
            "usize" => Some("NonZeroUsize"),
            "i8" => Some("NonZeroI8"),
            "i16" => Some("NonZeroI16"),
            "i32" => Some("NonZeroI32"),
            "i64" => Some("NonZeroI64"),
            "i128" => Some("NonZeroI128"),
            "isize" => Some("NonZeroIsize"),
            _ => None,
        };
    }
    match ident.as_str() {
        "u8" => Some("u8"),
        "u16" => Some("u16"),
        "u32" => Some("u32"),
        "u64" => Some("u64"),
        "u128" => Some("u128"),
        "usize" => Some("usize"),
        "i8" => Some("i8"),
        "i16" => Some("i16"),
        "i32" => Some("i32"),
        "i64" => Some("i64"),
        "i128" => Some("i128"),
        "isize" => Some("isize"),
        "NonZeroU8" => Some("NonZeroU8"),
        "NonZeroU16" => Some("NonZeroU16"),
        "NonZeroU32" => Some("NonZeroU32"),
        "NonZeroU64" => Some("NonZeroU64"),
        "NonZeroU128" => Some("NonZeroU128"),
        "NonZeroUsize" => Some("NonZeroUsize"),
        "NonZeroI8" => Some("NonZeroI8"),
        "NonZeroI16" => Some("NonZeroI16"),
        "NonZeroI32" => Some("NonZeroI32"),
        "NonZeroI64" => Some("NonZeroI64"),
        "NonZeroI128" => Some("NonZeroI128"),
        "NonZeroIsize" => Some("NonZeroIsize"),
        _ => None,
    }
}

#[derive(Default, Clone)]
struct VerinDomainImportScope {
    verin_modules: BTreeSet<String>,
    domain_macros: BTreeSet<String>,
}

impl VerinDomainImportScope {
    fn ingest_items<'a>(&mut self, items: impl IntoIterator<Item = &'a syn::Item>) {
        let bindings =
            collect_item_use_bindings(items.into_iter().filter(|item| !item_is_cfg_test(item)));
        for binding in bindings {
            let path: Vec<&str> = binding.path.iter().map(String::as_str).collect();
            match (path.as_slice(), binding.local_name.as_deref()) {
                (["verin"], Some(local)) => {
                    let _ = self.verin_modules.insert(local.to_owned());
                }
                (["verin", "domain"], Some(local)) => {
                    let _ = self.domain_macros.insert(local.to_owned());
                }
                (["verin"], None) => {
                    let _ = self.domain_macros.insert("domain".to_owned());
                }
                _ => {}
            }
        }
    }

    fn is_verin_domain_attr(&self, path: &syn::Path) -> bool {
        let segments: Vec<String> =
            path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        match segments.as_slice() {
            [single] => self.domain_macros.contains(single),
            [prefix, last] if last == "domain" => {
                prefix == "verin" || self.verin_modules.contains(prefix)
            }
            _ => false,
        }
    }
}

fn extract_numeric_domain_range(attr: &syn::Attribute) -> Option<(IntBound, IntBound)> {
    let syn::Meta::List(list) = &attr.meta else {
        return None;
    };
    let exprs = syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated
        .parse2(list.tokens.clone())
        .ok()?;
    for expr in exprs {
        if let syn::Expr::Range(range) = expr
            && matches!(range.limits, syn::RangeLimits::Closed(_))
            && let (Some(start), Some(end)) = (range.start.as_deref(), range.end.as_deref())
            && let (Some(lo), Some(hi)) = (parse_int_bound(start), parse_int_bound(end))
        {
            return Some((lo, hi));
        }
    }
    None
}

struct DomainBackingVisitor {
    scope: VerinDomainImportScope,
    violations: Vec<DomainBackingViolation>,
}

impl<'ast> Visit<'ast> for DomainBackingVisitor {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if item_is_cfg_test(&syn::Item::Mod(node.clone())) {
            return;
        }
        if let Some((_, items)) = &node.content {
            let saved = self.scope.clone();
            self.scope.ingest_items(items.iter());
            for item in items {
                self.visit_item(item);
            }
            self.scope = saved;
        }
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if item_is_cfg_test(&syn::Item::Struct(node.clone())) {
            return;
        }
        let syn::Fields::Unnamed(fields) = &node.fields else {
            return;
        };
        let mut iter = fields.unnamed.iter();
        let Some(field) = iter.next() else {
            return;
        };
        if iter.next().is_some() {
            return;
        }
        let Some(actual) = normalize_integer_backing_type(&field.ty) else {
            return;
        };
        for attr in &node.attrs {
            if !self.scope.is_verin_domain_attr(attr.path()) {
                continue;
            }
            let Some((min, max)) = extract_numeric_domain_range(attr) else {
                continue;
            };
            let Some(expected) = expected_tightest_backing(min, max) else {
                continue;
            };
            if actual != expected {
                self.violations.push(DomainBackingViolation {
                    line: node.ident.span().start().line,
                    struct_name: unraw_ident(&node.ident),
                    range: format!("{}..={}", min.format_display(), max.format_display()),
                    actual,
                    expected,
                });
            }
        }
        visit::visit_item_struct(self, node);
    }
}

/// Inspect Rust source code and return every `#[verin::domain(min..=max)]`
/// struct whose integer backing is wider than necessary or non-`NonZero*` when
/// `0` is excluded by the range.
pub(super) fn find_verin_domain_backing_violations(
    source: &str,
) -> Result<Vec<DomainBackingViolation>, String> {
    let parsed = syn::parse_file(source).map_err(|err| err.to_string())?;
    let mut visitor =
        DomainBackingVisitor { scope: VerinDomainImportScope::default(), violations: Vec::new() };
    visitor.scope.ingest_items(parsed.items.iter());
    for item in &parsed.items {
        visitor.visit_item(item);
    }
    Ok(visitor.violations)
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/domain_backing.rs"]
mod proptests;
