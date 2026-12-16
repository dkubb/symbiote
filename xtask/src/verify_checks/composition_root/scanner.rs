//! AST expression, item, block, and macro scanner for concrete port construction.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};

use super::catalog::{ConcretePortCatalog, ConcretePortInfo, peel_type_parens_and_groups};
use super::{ConcreteRealWorldPort, normalize_repo_rel_path};
use crate::verify_checks::cfg_resolver::{
    CfgExpr, conjoin_attrs_cfg, resolve_include_macro_file_strict, resolve_inline_mod_dirs,
    resolve_out_of_line_mod_files_all,
};
use crate::verify_checks::import_resolver::{ImportScope, extend_scope_with_type_aliases};
use crate::verify_checks::port_parity::PortTraitCatalog;
use crate::verify_checks::syn_helpers::{
    extract_macro_rules_expansion_bodies, is_inert_macro_path, is_macro_rules_path, item_attrs,
    module_search_dirs_for_known_root, rewrite_dollar_crate_tokens, unraw_ident,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ObservedPortImpl {
    pub(super) crate_name: String,
    pub(super) type_name: String,
    pub(super) port_trait: String,
    pub(super) rel_file: String,
    pub(super) line: usize,
}

#[expect(
    clippy::too_many_arguments,
    reason = "AST scan threads explicit repository, package, scope, cfg, catalog, and allowlist state without hidden globals"
)]
pub(super) fn scan_file_for_concrete_ports(
    repo_root: &Path,
    pkg_dir: &Path,
    pkg_name: &str,
    crate_ident: &str,
    file: &Path,
    rel_file: &str,
    mod_path: &[String],
    is_root_or_path_attr: bool,
    parent_scope: Option<&ImportScope>,
    inherited_cfg: &CfgExpr,
    catalog: &ConcretePortCatalog,
    port_traits: &PortTraitCatalog,
    record_port_impls: bool,
    allowed_pairs: &BTreeSet<(&str, &str)>,
    active_stack: &mut BTreeSet<PathBuf>,
    observed_allowances: &mut BTreeSet<(String, String)>,
    observed_port_impls: &mut Vec<ObservedPortImpl>,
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
        let mut scope = ImportScope::from_items(
            crate_ident,
            mod_path,
            parent_scope,
            false,
            &file_cfg,
            &parsed.items,
        )?;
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
            pkg_name,
            source_file: file,
            file_dir,
            path_attr_dir: &path_attr_dir,
            submod_dir: &submod_dir,
            crate_ident,
            rel_file,
            mod_path,
            catalog,
            port_traits,
            record_port_impls,
            allowed_pairs,
            active_stack,
            observed_allowances,
            observed_port_impls,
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
    pkg_name: &'a str,
    source_file: &'a Path,
    file_dir: &'a Path,
    path_attr_dir: &'a Path,
    submod_dir: &'a Path,
    crate_ident: &'a str,
    rel_file: &'a str,
    mod_path: &'a [String],
    catalog: &'a ConcretePortCatalog,
    port_traits: &'a PortTraitCatalog,
    record_port_impls: bool,
    allowed_pairs: &'a BTreeSet<(&'a str, &'a str)>,
    active_stack: &'a mut BTreeSet<PathBuf>,
    observed_allowances: &'a mut BTreeSet<(String, String)>,
    observed_port_impls: &'a mut Vec<ObservedPortImpl>,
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

    fn match_resolved_type(
        &self,
        resolved: &[String],
        query_cfg: &CfgExpr,
    ) -> Option<&ConcretePortInfo> {
        if let Some(entries) = self.catalog.public_paths.get(resolved)
            && let Some((key, _)) = entries.iter().find(|(_, cfg)| {
                CfgExpr::and(query_cfg.clone(), (*cfg).clone()).is_possibly_satisfiable()
            })
        {
            return self.catalog.port_by_key.get(key);
        }
        if resolved.first().map(String::as_str) == Some(self.crate_ident)
            && let Some(entries) = self.catalog.internal_paths.get(resolved)
            && let Some((key, _)) = entries.iter().find(|(_, cfg)| {
                CfgExpr::and(query_cfg.clone(), (*cfg).clone()).is_possibly_satisfiable()
            })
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
        for (candidate, cand_cfg) in scope.resolve_path(path, query_cfg)? {
            if let Some(info) = self.match_resolved_type(&candidate, &cand_cfg) {
                return Ok(Some(info.port));
            }
            // Associated function/const call: `ConcretePort::new` or `crate::mod::ConcretePort::open`.
            if candidate.len() >= 3
                && let Some(assoc) = candidate.last()
                && let Some(info) =
                    self.match_resolved_type(&candidate[..candidate.len() - 1], &cand_cfg)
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
        for (candidate, cand_cfg) in scope.resolve_path(path, query_cfg)? {
            if let Some(info) = self.match_resolved_type(&candidate, &cand_cfg) {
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

fn format_non_path_self_ty(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Tuple(t) if t.elems.is_empty() => "()".to_owned(),
        syn::Type::Tuple(_) => "(...)".to_owned(),
        syn::Type::Slice(_) => "[_]".to_owned(),
        syn::Type::Array(_) => "[_; _]".to_owned(),
        syn::Type::TraitObject(_) => "dyn _".to_owned(),
        syn::Type::Ptr(_) => "*_".to_owned(),
        _ => "<non-path>".to_owned(),
    }
}

fn extract_impl_self_type_name(item_impl: &syn::ItemImpl) -> Option<String> {
    let type_params: BTreeSet<String> =
        item_impl.generics.type_params().map(|param| unraw_ident(&param.ident)).collect();
    let mut cur = item_impl.self_ty.as_ref();
    loop {
        match cur {
            syn::Type::Reference(tr) => cur = tr.elem.as_ref(),
            syn::Type::Group(tg) => cur = tg.elem.as_ref(),
            syn::Type::Paren(tp) => cur = tp.elem.as_ref(),
            _ => break,
        }
    }
    match cur {
        syn::Type::Path(tp) if tp.qself.is_none() => {
            if tp.path.leading_colon.is_none()
                && tp.path.segments.len() == 1
                && let Some(only) = tp.path.segments.first()
                && type_params.contains(&unraw_ident(&only.ident))
            {
                return None;
            }
            tp.path.segments.last().map(|seg| unraw_ident(&seg.ident))
        }
        other => Some(format_non_path_self_ty(other)),
    }
}

fn is_default_trait_path(raw_segs: &[String], resolved: &[Vec<String>]) -> bool {
    if !resolved.is_empty() {
        return resolved.iter().any(|path| {
            let refs: Vec<&str> = path.iter().map(String::as_str).collect();
            matches!(
                refs.as_slice(),
                ["core" | "std", "default", "Default"] | ["core" | "std", "prelude", .., "Default"]
            )
        });
    }
    raw_segs.len() == 1 && raw_segs[0] == "Default"
}

fn scan_impl_items_for_concrete_ports(
    item_impl: &syn::ItemImpl,
    scope: &ImportScope,
    self_port: Option<ConcreteRealWorldPort>,
    item_cfg: &CfgExpr,
    ctx: &mut ConcretePortScanCtx<'_>,
) -> Result<(), String> {
    if ctx.record_port_impls
        && let Some((trait_path, _)) = &item_impl.trait_
    {
        for (candidate, cand_cfg) in scope.resolve_path(trait_path, item_cfg)? {
            if let Some((_, port_trait_name)) =
                ctx.port_traits.match_resolved_trait(ctx.crate_ident, &candidate, &cand_cfg)
            {
                if let Some(type_name) = extract_impl_self_type_name(item_impl) {
                    let line =
                        trait_path.segments.first().map_or(1, |s| s.ident.span().start().line);
                    ctx.observed_port_impls.push(ObservedPortImpl {
                        crate_name: ctx.pkg_name.to_owned(),
                        type_name,
                        port_trait: port_trait_name.clone(),
                        rel_file: ctx.rel_file.to_owned(),
                        line,
                    });
                }
                break;
            }
        }
    }
    let impl_self_port = match peel_type_parens_and_groups(item_impl.self_ty.as_ref()) {
        syn::Type::Path(tp) if tp.qself.is_none() => {
            ctx.match_type_path(&tp.path, scope, self_port, item_cfg)?
        }
        _ => None,
    };
    if let Some(port) = impl_self_port
        && let Some((trait_path, _)) = &item_impl.trait_
    {
        let raw_segs: Vec<String> =
            trait_path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        let resolved: Vec<Vec<String>> =
            scope.resolve_path(trait_path, item_cfg)?.into_iter().map(|(path, _)| path).collect();
        if is_default_trait_path(&raw_segs, &resolved) {
            let line = trait_path.segments.first().map_or(1, |s| s.ident.span().start().line);
            ctx.violation = Some(format!(
                "composition-root violation in `{}:{line}`: concrete real-world port `{}::{}` must not implement `Default` (enables non-root construction via `Default::default()` or `#[derive(Default)]`)",
                ctx.rel_file, port.crate_name, port.type_name
            ));
            return Ok(());
        }
    }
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
    let mut child_mod_path = ctx.mod_path.to_vec();
    child_mod_path.push(unraw_ident(&item_mod.ident));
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
                &child_mod_path,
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
                pkg_name: ctx.pkg_name,
                source_file: ctx.source_file,
                file_dir: ctx.file_dir,
                path_attr_dir: &inner_dir,
                submod_dir: &inner_dir,
                crate_ident: ctx.crate_ident,
                rel_file: ctx.rel_file,
                mod_path: &child_mod_path,
                catalog: ctx.catalog,
                port_traits: ctx.port_traits,
                record_port_impls: ctx.record_port_impls,
                allowed_pairs: ctx.allowed_pairs,
                active_stack: ctx.active_stack,
                observed_allowances: ctx.observed_allowances,
                observed_port_impls: ctx.observed_port_impls,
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
            ctx.pkg_name,
            ctx.crate_ident,
            &mod_file,
            &mod_rel,
            &child_mod_path,
            is_path_attr,
            Some(scope),
            &branch_cfg,
            ctx.catalog,
            ctx.port_traits,
            ctx.record_port_impls,
            ctx.allowed_pairs,
            ctx.active_stack,
            ctx.observed_allowances,
            ctx.observed_port_impls,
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
            ctx.mod_path,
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
            if let syn::Type::Path(tp) = peel_type_parens_and_groups(qself.ty.as_ref())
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
            ctx.mod_path,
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

fn is_standalone_equals(tokens: &[TokenTree], idx: usize) -> bool {
    let TokenTree::Punct(p) = &tokens[idx] else {
        return false;
    };
    if p.as_char() != '=' {
        return false;
    }
    let prev_joins = idx > 0
        && matches!(
            &tokens[idx - 1],
            TokenTree::Punct(prev)
                if prev.spacing() == proc_macro2::Spacing::Joint
                    && matches!(
                        prev.as_char(),
                        '=' | '!' | '<' | '>' | '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^'
                    )
        );
    let next_joins = p.spacing() == proc_macro2::Spacing::Joint
        && matches!(tokens.get(idx + 1), Some(TokenTree::Punct(next)) if matches!(next.as_char(), '=' | '>'));
    !prev_joins && !next_joins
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
    // Split metavariable-mixed statements such as `let $x = SystemClock::new()`
    // on standalone `=` so the RHS expression can still parse and resolve.
    if let Some(eq_idx) = (0..chunk.len()).find(|&idx| is_standalone_equals(&chunk, idx)) {
        let lhs = chunk[..eq_idx].to_vec();
        let rhs = chunk[eq_idx + 1..].to_vec();
        if !lhs.is_empty() {
            scan_macro_fallback_chunk(lhs, scope, self_port, inherited_cfg, ctx)?;
        }
        if !rhs.is_empty() {
            scan_macro_fallback_chunk(rhs, scope, self_port, inherited_cfg, ctx)?;
        }
        return Ok(());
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
    if is_inert_macro_path(&mac.path) {
        return Ok(());
    }
    if is_macro_rules_path(&mac.path) {
        for body in extract_macro_rules_expansion_bodies(mac.tokens.clone()) {
            let normalized = rewrite_dollar_crate_tokens(body);
            scan_macro_tokens_for_concrete_ports(normalized, scope, self_port, inherited_cfg, ctx)?;
            if ctx.violation.is_some() {
                return Ok(());
            }
        }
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
                pkg_name: ctx.pkg_name,
                source_file: &inc_file,
                file_dir: inc_dir,
                path_attr_dir: inc_dir,
                submod_dir: inc_dir,
                crate_ident: ctx.crate_ident,
                rel_file: &inc_rel,
                mod_path: ctx.mod_path,
                catalog: ctx.catalog,
                port_traits: ctx.port_traits,
                record_port_impls: ctx.record_port_impls,
                allowed_pairs: ctx.allowed_pairs,
                active_stack: ctx.active_stack,
                observed_allowances: ctx.observed_allowances,
                observed_port_impls: ctx.observed_port_impls,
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
