//! `#[cfg(...)]` satisfiability solver and cfg-aware `include!`/`#[path]` module resolution.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};

use super::syn_helpers::{item_attrs, unraw_ident};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CfgExpr {
    True,
    False,
    Atom(String),
    Not(Box<Self>),
    All(Vec<Self>),
    Any(Vec<Self>),
}

impl CfgExpr {
    pub(super) fn and(lhs: Self, rhs: Self) -> Self {
        Self::All(vec![lhs, rhs]).simplify()
    }

    pub(super) fn or(lhs: Self, rhs: Self) -> Self {
        Self::Any(vec![lhs, rhs]).simplify()
    }

    pub(super) fn negate(self) -> Self {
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
pub(super) enum Satisfiability {
    Sat,
    Unsat,
    Indeterminate,
}

impl CfgExpr {
    pub(super) fn satisfiability(&self) -> Satisfiability {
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

    pub(super) fn is_definitely_satisfiable(&self) -> bool {
        self.satisfiability() == Satisfiability::Sat
    }

    pub(super) fn is_possibly_satisfiable(&self) -> bool {
        self.satisfiability() != Satisfiability::Unsat
    }
}

fn path_unraw_single_ident(path: &syn::Path) -> Option<String> {
    if path.leading_colon.is_none()
        && path.segments.len() == 1
        && let Some(seg) = path.segments.first()
        && seg.arguments.is_empty()
    {
        return Some(unraw_ident(&seg.ident));
    }
    None
}

fn parse_cfg_expr(input: syn::parse::ParseStream<'_>) -> syn::Result<CfgExpr> {
    if input.peek(syn::LitBool) {
        let lit: syn::LitBool = input.parse()?;
        return Ok(if lit.value { CfgExpr::True } else { CfgExpr::False });
    }
    let path: syn::Path = input.parse()?;
    let single_ident = path_unraw_single_ident(&path);
    let key =
        path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect::<Vec<_>>().join("::");
    if input.peek(syn::token::Paren) {
        let content;
        let _paren = syn::parenthesized!(content in input);
        if single_ident.as_deref() == Some("all") {
            let items = content.parse_terminated(parse_cfg_expr, syn::Token![,])?;
            return Ok(CfgExpr::All(items.into_iter().collect()));
        }
        if single_ident.as_deref() == Some("any") {
            let items = content.parse_terminated(parse_cfg_expr, syn::Token![,])?;
            return Ok(CfgExpr::Any(items.into_iter().collect()));
        }
        if single_ident.as_deref() == Some("not") {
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
    if single_ident.as_deref() == Some("test") {
        return Ok(CfgExpr::False);
    }
    Ok(CfgExpr::Atom(key))
}

pub(super) fn parse_cfg_expr_tokens(tokens: TokenStream) -> Option<CfgExpr> {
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

pub(super) fn parse_cfg_attr_args(tokens: TokenStream) -> Option<(CfgExpr, Vec<syn::Meta>)> {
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

pub(super) fn conjoin_attrs_cfg(inherited: &CfgExpr, attrs: &[syn::Attribute]) -> Option<CfgExpr> {
    let combined = CfgExpr::and(inherited.clone(), attrs_cfg_expr(attrs));
    combined.is_possibly_satisfiable().then_some(combined)
}

pub(super) fn conjoin_attrs_cfg_strict(
    inherited: &CfgExpr,
    attrs: &[syn::Attribute],
) -> Option<CfgExpr> {
    let combined = CfgExpr::and(inherited.clone(), attrs_cfg_expr(attrs));
    combined.is_definitely_satisfiable().then_some(combined)
}

pub(super) fn has_cfg_test_attr(attrs: &[syn::Attribute]) -> bool {
    conjoin_attrs_cfg(&CfgExpr::True, attrs).is_none()
}

pub(super) fn item_is_cfg_test(item: &syn::Item) -> bool {
    has_cfg_test_attr(item_attrs(item))
}

pub(crate) fn eval_static_str_tokens(
    stream: TokenStream,
    manifest_dir: Option<&Path>,
) -> Option<String> {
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

pub(super) fn resolve_include_macro_file_strict(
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

fn meta_path_segments(meta: &syn::Meta) -> Vec<String> {
    meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect()
}

fn is_cfg_attr_segments(segs: &[&str]) -> bool {
    matches!(segs, ["cfg_attr"] | ["core" | "std", "cfg_attr"])
}

fn extract_path_attr_literal(meta: &syn::Meta) -> Option<String> {
    if let syn::Meta::NameValue(nv) = meta
        && let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(lit), .. }) = &nv.value
    {
        return Some(lit.value());
    }
    None
}

/// Extract all `#[path = "..."]` string literals from `meta`, descending
/// unconditionally through nested `#[cfg_attr(..., ...)]` wrappers (used by
/// workspace-wide AST hygiene scanning across both production and test code).
pub(crate) fn extract_unconditional_mod_path_attrs(meta: &syn::Meta, out: &mut Vec<String>) {
    let segs = meta_path_segments(meta);
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if seg_refs.as_slice() == ["path"] {
        if let Some(lit) = extract_path_attr_literal(meta) {
            out.push(lit);
        }
        return;
    }
    if is_cfg_attr_segments(&seg_refs)
        && let syn::Meta::List(list) = meta
        && let Some((_, metas)) = parse_cfg_attr_args(list.tokens.clone())
    {
        for nested in &metas {
            extract_unconditional_mod_path_attrs(nested, out);
        }
    }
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
    let segs = meta_path_segments(meta);
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if seg_refs.as_slice() == ["path"] {
        if let Some(lit) = extract_path_attr_literal(meta) {
            out.push((inherited_cfg.clone(), lit));
            return Ok(());
        }
        return Err(format!(
            "unsupported `#[path = ...]` attribute form in `{}`: expected string literal",
            source_file.display()
        ));
    }
    if is_cfg_attr_segments(&seg_refs)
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

pub(super) fn resolve_out_of_line_mod_files_all(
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

pub(super) fn resolve_inline_mod_dirs(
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
