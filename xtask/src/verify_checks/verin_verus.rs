//! Enforcement that every workspace package using `#[verin::...]` macros
//! enables `[package.metadata.verus] verify = true`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, TokenStream, TokenTree};

use crate::collect_files;

use super::syn_helpers::{
    SynUseBinding, collect_item_use_bindings, collect_matcher_metavars, collect_token_use_bindings,
    extract_macro_rules_arms, extract_macro_rules_expansion_bodies, extract_mod_path_attr,
    is_inert_macro_path, is_macro_rules_path, items_affect_local_scope, module_search_dirs,
    resolve_out_of_line_mod_file, rewrite_dollar_crate_tokens, unraw_ident, visit_item_macro_rules,
};
use super::verin_pin::parse_crate_verus_manifest;

/// Enforce that every workspace crate, app, or `xtask` defining
/// `#[verin::domain]`, `#[verin::model]`, or `#[verin::closed_set]` enables
/// Verus verification (`[package.metadata.verus] verify = true`) with zero
/// allowlist exemptions.
///
/// Manifest validation takes precedence over source scanning: each package's
/// `Cargo.toml` is read and parsed first (failing closed on unreadable or
/// malformed manifests), packages declaring `[package.metadata.verus] verify = true`
/// skip `src/` AST scanning by design, and unverified packages scan `src/`
/// fail-closed.
pub(crate) fn check_verin_crates_enable_verus(repo_root: &Path) -> Result<(), String> {
    let mut pkg_targets: Vec<(String, PathBuf)> = Vec::new();
    for root in ["crates", "apps"] {
        let root_dir = repo_root.join(root);
        if !root_dir.is_dir() {
            continue;
        }
        let mut pkg_dirs = Vec::new();
        for entry in crate::read_dir_entries(&root_dir)? {
            let path = entry.path();
            if path.is_dir() && path.join("Cargo.toml").is_file() {
                pkg_dirs.push(path);
            }
        }
        pkg_dirs.sort();

        for pkg_dir in pkg_dirs {
            let dir_name = pkg_dir.file_name().map_or_default(|n| n.to_string_lossy().into_owned());
            pkg_targets.push((format!("{root}/{dir_name}"), pkg_dir));
        }
    }
    let xtask_dir = repo_root.join("xtask");
    if xtask_dir.is_dir() && xtask_dir.join("Cargo.toml").is_file() {
        pkg_targets.push(("xtask".to_owned(), xtask_dir));
    }

    for (rel_key, pkg_dir) in pkg_targets {
        let manifest_path = pkg_dir.join("Cargo.toml");
        let manifest_content = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let parsed = parse_crate_verus_manifest(&manifest_content, &toml::Table::new())
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;

        if parsed.verus_verified {
            continue;
        }

        let src_dir = pkg_dir.join("src");
        if crate_src_uses_verin_macros(&src_dir)? {
            return Err(format!(
                "`{rel_key}` defines `#[verin::...]` types without `[package.metadata.verus] verify = true` in `{}`",
                manifest_path.display(),
            ));
        }
    }

    Ok(())
}

const VERIN_ATTR_MACROS: &[&str] = &["domain", "model", "closed_set"];

#[derive(Debug, Default, PartialEq, Eq)]
struct VerinNs {
    crates: BTreeSet<String>,
    preludes: BTreeSet<String>,
    attrs: BTreeSet<String>,
    mod_edges: BTreeMap<String, BTreeSet<usize>>,
}

impl VerinNs {
    fn with_root_verin() -> Self {
        Self {
            crates: BTreeSet::from(["verin".to_owned()]),
            preludes: BTreeSet::new(),
            attrs: BTreeSet::new(),
            mod_edges: BTreeMap::new(),
        }
    }

    fn insert_all_attrs(&mut self) -> bool {
        let mut changed = false;
        for &macro_name in VERIN_ATTR_MACROS {
            changed |= self.attrs.insert(macro_name.to_owned());
        }
        changed
    }

    fn insert_mod_edge(&mut self, name: &str, target: usize) -> bool {
        self.mod_edges.entry(name.to_owned()).or_default().insert(target)
    }

    fn merge_from(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for item in &other.crates {
            changed |= self.crates.insert(item.clone());
        }
        for item in &other.preludes {
            changed |= self.preludes.insert(item.clone());
        }
        for item in &other.attrs {
            changed |= self.attrs.insert(item.clone());
        }
        for (name, targets) in &other.mod_edges {
            let entry = self.mod_edges.entry(name.clone()).or_default();
            for &target in targets {
                changed |= entry.insert(target);
            }
        }
        changed
    }
}

#[derive(Debug, Default)]
struct VerinModuleNode {
    parent: Option<usize>,
    scope_base: Option<usize>,
    bindings: Vec<SynUseBinding>,
    scope: VerinNs,
    exports: VerinNs,
    inline_children: BTreeMap<String, usize>,
}

struct VerinScopeCheckpoint {
    nodes_len: usize,
    saved_macros: Vec<(String, Option<bool>)>,
}

#[derive(Debug)]
struct VerinScopeGraph {
    nodes: Vec<VerinModuleNode>,
    macro_forwards: BTreeMap<String, bool>,
}

impl VerinScopeGraph {
    fn from_items(items: &[syn::Item]) -> Self {
        let mut graph = Self {
            nodes: vec![VerinModuleNode {
                parent: None,
                scope_base: None,
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            }],
            macro_forwards: BTreeMap::new(),
        };
        let item_refs: Vec<&syn::Item> = items.iter().collect();
        graph.register_module_items(0, &item_refs, None);
        graph.solve_fixpoint();
        graph
    }

    fn record_macro_rules(
        &mut self,
        name: &str,
        body: TokenStream,
        saved: Option<&mut Vec<(String, Option<bool>)>>,
    ) {
        let forwards = macro_rules_forwards_verin_attrs(body);
        let prev = self.macro_forwards.get(name).copied();
        let next = prev.map_or(forwards, |existing| existing | forwards);
        if prev != Some(next) {
            if let Some(log) = saved {
                log.push((name.to_owned(), prev));
            }
            self.macro_forwards.insert(name.to_owned(), next);
        }
    }

    fn record_item_macro_rules(
        &mut self,
        item: &syn::Item,
        mut saved: Option<&mut Vec<(String, Option<bool>)>>,
    ) {
        visit_item_macro_rules(item, &mut |name, body| {
            self.record_macro_rules(name, body, saved.as_deref_mut());
        });
    }

    fn is_non_forwarding_macro_path(&self, path: &syn::Path) -> bool {
        path.get_ident().is_some_and(|id| self.is_non_forwarding_macro_name(&unraw_ident(id)))
    }

    fn is_non_forwarding_macro_name(&self, name: &str) -> bool {
        self.macro_forwards.get(name).is_some_and(|&forwards| !forwards)
    }

    fn register_module_items(
        &mut self,
        mod_id: usize,
        items: &[&syn::Item],
        mut saved: Option<&mut Vec<(String, Option<bool>)>>,
    ) {
        let bindings = collect_item_use_bindings(items.iter().copied());
        self.nodes[mod_id].bindings.extend(bindings);
        for &item in items {
            self.record_item_macro_rules(item, saved.as_deref_mut());
            if let syn::Item::Mod(m) = item
                && let Some((_, mod_items)) = &m.content
            {
                let name = unraw_ident(&m.ident);
                let child_id = self.nodes.len();
                self.nodes.push(VerinModuleNode {
                    parent: Some(mod_id),
                    scope_base: None,
                    bindings: Vec::new(),
                    scope: VerinNs::with_root_verin(),
                    exports: VerinNs::default(),
                    inline_children: BTreeMap::new(),
                });
                self.nodes[mod_id].inline_children.insert(name.clone(), child_id);
                self.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
                if !matches!(m.vis, syn::Visibility::Inherited) {
                    self.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
                }
                let child_refs: Vec<&syn::Item> = mod_items.iter().collect();
                self.register_module_items(child_id, &child_refs, saved.as_deref_mut());
            }
        }
    }

    fn push_scope_with_items(
        &mut self,
        enclosing: usize,
        items: &[&syn::Item],
    ) -> (VerinScopeCheckpoint, usize) {
        let nodes_len = self.nodes.len();
        let mut saved_macros = Vec::new();
        let parent = self.nodes[enclosing].parent;
        self.nodes.push(VerinModuleNode {
            parent,
            scope_base: Some(enclosing),
            bindings: Vec::new(),
            scope: VerinNs::default(),
            exports: VerinNs::default(),
            inline_children: BTreeMap::new(),
        });
        self.register_module_items(nodes_len, items, Some(&mut saved_macros));
        self.solve_fixpoint_from(nodes_len);
        (VerinScopeCheckpoint { nodes_len, saved_macros }, nodes_len)
    }

    fn push_scope_with_bindings(
        &mut self,
        enclosing: usize,
        bindings: Vec<SynUseBinding>,
    ) -> (VerinScopeCheckpoint, usize) {
        let nodes_len = self.nodes.len();
        let parent = self.nodes[enclosing].parent;
        self.nodes.push(VerinModuleNode {
            parent,
            scope_base: Some(enclosing),
            bindings,
            scope: VerinNs::default(),
            exports: VerinNs::default(),
            inline_children: BTreeMap::new(),
        });
        self.solve_fixpoint_from(nodes_len);
        (VerinScopeCheckpoint { nodes_len, saved_macros: Vec::new() }, nodes_len)
    }

    fn pop_scope(&mut self, checkpoint: VerinScopeCheckpoint) {
        self.nodes.truncate(checkpoint.nodes_len);
        for (name, previous) in checkpoint.saved_macros.into_iter().rev() {
            match previous {
                Some(val) => {
                    self.macro_forwards.insert(name, val);
                }
                None => {
                    self.macro_forwards.remove(&name);
                }
            }
        }
    }

    fn with_item_scope<T>(
        &mut self,
        enclosing: usize,
        items: &[&syn::Item],
        f: impl FnOnce(&mut Self, usize) -> T,
    ) -> T {
        let (checkpoint, local_id) = self.push_scope_with_items(enclosing, items);
        let result = f(self, local_id);
        self.pop_scope(checkpoint);
        result
    }

    fn with_binding_scope<T>(
        &mut self,
        enclosing: usize,
        bindings: Vec<SynUseBinding>,
        f: impl FnOnce(&mut Self, usize) -> T,
    ) -> T {
        let (checkpoint, local_id) = self.push_scope_with_bindings(enclosing, bindings);
        let result = f(self, local_id);
        self.pop_scope(checkpoint);
        result
    }

    fn is_self_or_ancestor(&self, candidate: usize, mut viewer: usize) -> bool {
        loop {
            if candidate == viewer {
                return true;
            }
            let Some(parent) = self.nodes[viewer].parent else {
                return false;
            };
            viewer = parent;
        }
    }

    fn any_in_scope(&self, mut mod_id: usize, mut predicate: impl FnMut(&VerinNs) -> bool) -> bool {
        loop {
            if predicate(&self.nodes[mod_id].scope) {
                return true;
            }
            let Some(base) = self.nodes[mod_id].scope_base else {
                return false;
            };
            mod_id = base;
        }
    }

    fn any_in_view(
        &self,
        viewer: usize,
        target: usize,
        mut predicate: impl FnMut(&VerinNs) -> bool,
    ) -> bool {
        if self.is_self_or_ancestor(target, viewer) {
            self.any_in_scope(target, predicate)
        } else {
            predicate(&self.nodes[target].exports)
        }
    }

    fn visit_scope(&self, mut mod_id: usize, mut visit: impl FnMut(&VerinNs)) {
        loop {
            visit(&self.nodes[mod_id].scope);
            let Some(base) = self.nodes[mod_id].scope_base else {
                return;
            };
            mod_id = base;
        }
    }

    fn visit_view(&self, viewer: usize, target: usize, mut visit: impl FnMut(&VerinNs)) {
        if self.is_self_or_ancestor(target, viewer) {
            self.visit_scope(target, visit);
        } else {
            visit(&self.nodes[target].exports);
        }
    }

    fn scope_mod_edges(&self, mod_id: usize, name: &str) -> Option<BTreeSet<usize>> {
        let mut targets = BTreeSet::new();
        self.visit_scope(mod_id, |ns| {
            if let Some(edges) = ns.mod_edges.get(name) {
                targets.extend(edges.iter().copied());
            }
        });
        (!targets.is_empty()).then_some(targets)
    }

    fn walk_super(&self, mut mod_id: usize, count: usize) -> Option<usize> {
        for _ in 0..count {
            mod_id = self.nodes[mod_id].parent?;
        }
        Some(mod_id)
    }

    fn resolve_relative_root<'a>(
        &self,
        mod_id: usize,
        segs: &'a [&'a str],
    ) -> Option<(usize, &'a [&'a str])> {
        if let ["crate", rest @ ..] = segs {
            return Some((0, rest));
        }
        if let ["self", rest @ ..] = segs {
            return Some((mod_id, rest));
        }
        let super_count = segs.iter().take_while(|&&seg| seg == "super").count();
        if super_count > 0 {
            let target = self.walk_super(mod_id, super_count)?;
            return Some((target, &segs[super_count..]));
        }
        Some((mod_id, segs))
    }

    fn solve_fixpoint(&mut self) {
        self.solve_fixpoint_from(0);
    }

    fn solve_fixpoint_from(&mut self, start_mod: usize) {
        loop {
            let mut changed = false;
            for mod_id in start_mod..self.nodes.len() {
                let bindings_len = self.nodes[mod_id].bindings.len();
                for binding_idx in 0..bindings_len {
                    let delta =
                        self.eval_binding(mod_id, &self.nodes[mod_id].bindings[binding_idx]);
                    let is_exported = self.nodes[mod_id].bindings[binding_idx].is_exported;
                    if self.nodes[mod_id].scope.merge_from(&delta) {
                        changed = true;
                    }
                    if is_exported && self.nodes[mod_id].exports.merge_from(&delta) {
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    fn eval_binding(&self, mod_id: usize, binding: &SynUseBinding) -> VerinNs {
        let mut delta = VerinNs::default();
        let segs: Vec<&str> = binding.path.iter().map(String::as_str).collect();
        let local_name = binding.local_name.as_deref();
        if !binding.leading_colon {
            if let ["crate", rest @ ..] = segs.as_slice() {
                self.eval_from_nodes(mod_id, BTreeSet::from([0]), rest, local_name, &mut delta);
                eval_verin_unresolved_suffix_fallback(rest, local_name, &mut delta);
                return delta;
            }
            if let ["self", rest @ ..] = segs.as_slice() {
                self.eval_from_nodes(
                    mod_id,
                    BTreeSet::from([mod_id]),
                    rest,
                    local_name,
                    &mut delta,
                );
                eval_verin_unresolved_suffix_fallback(rest, local_name, &mut delta);
                return delta;
            }
            let super_count = segs.iter().take_while(|&&seg| seg == "super").count();
            if super_count > 0 {
                if let Some(target_id) = self.walk_super(mod_id, super_count) {
                    self.eval_from_nodes(
                        mod_id,
                        BTreeSet::from([target_id]),
                        &segs[super_count..],
                        local_name,
                        &mut delta,
                    );
                }
                eval_verin_unresolved_suffix_fallback(&segs[super_count..], local_name, &mut delta);
                return delta;
            }
            if let Some(targets) = segs.first().and_then(|head| self.scope_mod_edges(mod_id, head))
            {
                let rest = &segs[1..];
                self.eval_from_nodes(mod_id, targets, rest, local_name, &mut delta);
                eval_verin_unresolved_suffix_fallback(rest, local_name, &mut delta);
                return delta;
            }
        }
        self.eval_direct_binding(mod_id, binding.leading_colon, &segs, local_name, &mut delta);
        delta
    }

    fn eval_direct_binding(
        &self,
        mod_id: usize,
        leading_colon: bool,
        segs: &[&str],
        local_name: Option<&str>,
        delta: &mut VerinNs,
    ) {
        let is_verin_root = |root: &str| {
            if leading_colon {
                root == "verin"
            } else {
                self.any_in_scope(mod_id, |ns| ns.crates.contains(root))
            }
        };
        match segs {
            [root] if is_verin_root(root) => {
                if let Some(alias) = local_name {
                    delta.crates.insert(alias.to_owned());
                } else {
                    delta.preludes.insert("prelude".to_owned());
                    delta.insert_all_attrs();
                }
            }
            [root, "prelude"] if is_verin_root(root) => {
                if let Some(alias) = local_name {
                    delta.preludes.insert(alias.to_owned());
                } else {
                    delta.insert_all_attrs();
                }
            }
            [root, item] | [root, "prelude", item]
                if is_verin_root(root) && VERIN_ATTR_MACROS.contains(item) =>
            {
                if let Some(alias) = local_name {
                    delta.attrs.insert(alias.to_owned());
                }
            }
            [pre]
                if !leading_colon && self.any_in_scope(mod_id, |ns| ns.preludes.contains(*pre)) =>
            {
                if let Some(alias) = local_name {
                    delta.preludes.insert(alias.to_owned());
                } else {
                    delta.insert_all_attrs();
                }
            }
            [pre, item]
                if !leading_colon
                    && self.any_in_scope(mod_id, |ns| ns.preludes.contains(*pre))
                    && VERIN_ATTR_MACROS.contains(item) =>
            {
                if let Some(alias) = local_name {
                    delta.attrs.insert(alias.to_owned());
                }
            }
            [item]
                if !leading_colon && self.any_in_scope(mod_id, |ns| ns.attrs.contains(*item)) =>
            {
                if let Some(alias) = local_name {
                    delta.attrs.insert(alias.to_owned());
                }
            }
            _ => {}
        }
    }

    fn eval_from_nodes(
        &self,
        viewer: usize,
        mut frontier: BTreeSet<usize>,
        mut rest: &[&str],
        local_name: Option<&str>,
        delta: &mut VerinNs,
    ) {
        loop {
            if frontier.is_empty() {
                return;
            }
            match rest {
                [] => {
                    for &id in &frontier {
                        if let Some(alias) = local_name {
                            delta.insert_mod_edge(alias, id);
                        } else {
                            self.visit_view(viewer, id, |ns| {
                                delta.merge_from(ns);
                            });
                        }
                    }
                    return;
                }
                [name] => {
                    for &id in &frontier {
                        self.visit_view(viewer, id, |source| {
                            eval_verin_leaf_in_ns(source, name, local_name, delta);
                            if let Some(targets) = source.mod_edges.get(*name) {
                                for &target in targets {
                                    if let Some(alias) = local_name {
                                        delta.insert_mod_edge(alias, target);
                                    } else {
                                        self.visit_view(viewer, target, |ns| {
                                            delta.merge_from(ns);
                                        });
                                    }
                                }
                            }
                        });
                    }
                    return;
                }
                [head, tail @ ..] => {
                    for &id in &frontier {
                        self.visit_view(viewer, id, |source| {
                            eval_verin_multi_in_ns(source, rest, local_name, delta);
                        });
                    }
                    let mut next = BTreeSet::new();
                    for &id in &frontier {
                        self.visit_view(viewer, id, |ns| {
                            if let Some(targets) = ns.mod_edges.get(*head) {
                                next.extend(targets.iter().copied());
                            }
                        });
                    }
                    frontier = next;
                    rest = tail;
                }
            }
        }
    }
}

fn eval_verin_leaf_in_ns(
    source: &VerinNs,
    name: &str,
    local_name: Option<&str>,
    delta: &mut VerinNs,
) {
    if source.crates.contains(name) {
        if let Some(alias) = local_name {
            delta.crates.insert(alias.to_owned());
        } else {
            delta.preludes.insert("prelude".to_owned());
            delta.insert_all_attrs();
        }
    }
    if source.preludes.contains(name) {
        if let Some(alias) = local_name {
            delta.preludes.insert(alias.to_owned());
        } else {
            delta.insert_all_attrs();
        }
    }
    if source.attrs.contains(name)
        && let Some(alias) = local_name
    {
        delta.attrs.insert(alias.to_owned());
    }
}

fn eval_verin_multi_in_ns(
    source: &VerinNs,
    rest: &[&str],
    local_name: Option<&str>,
    delta: &mut VerinNs,
) {
    match rest {
        [root, "prelude"] if source.crates.contains(*root) => {
            if let Some(alias) = local_name {
                delta.preludes.insert(alias.to_owned());
            } else {
                delta.insert_all_attrs();
            }
        }
        [root, item] | [root, "prelude", item]
            if source.crates.contains(*root) && VERIN_ATTR_MACROS.contains(item) =>
        {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [pre, item] if source.preludes.contains(*pre) && VERIN_ATTR_MACROS.contains(item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        _ => {}
    }
}

fn eval_verin_unresolved_suffix_fallback(
    segs: &[&str],
    local_name: Option<&str>,
    delta: &mut VerinNs,
) {
    match segs {
        [.., "verin"] => {
            if let Some(alias) = local_name {
                delta.crates.insert(alias.to_owned());
            } else {
                delta.preludes.insert("prelude".to_owned());
                delta.insert_all_attrs();
            }
        }
        [.., "verin", "prelude"] => {
            if let Some(alias) = local_name {
                delta.preludes.insert(alias.to_owned());
            } else {
                delta.insert_all_attrs();
            }
        }
        [.., "verin", item] | [.., "verin", "prelude", item]
            if VERIN_ATTR_MACROS.contains(item) =>
        {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        _ => {}
    }
}

fn scope_matches_verin_path(scope: &VerinNs, has_leading: bool, seg_refs: &[&str]) -> bool {
    let is_verin_root = |root: &str| {
        if has_leading { root == "verin" } else { scope.crates.contains(root) }
    };
    match seg_refs {
        [root, item] if VERIN_ATTR_MACROS.contains(item) => {
            is_verin_root(root) || (!has_leading && scope.preludes.contains(*root))
        }
        [root, "prelude", item] if VERIN_ATTR_MACROS.contains(item) => is_verin_root(root),
        [item] if !has_leading => scope.attrs.contains(*item),
        _ => false,
    }
}

fn meta_uses_verin(meta: &syn::Meta, graph: &VerinScopeGraph, mod_id: usize) -> bool {
    let path = meta.path();
    let has_leading = path.leading_colon.is_some();
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();

    if graph.any_in_scope(mod_id, |ns| scope_matches_verin_path(ns, has_leading, &seg_refs)) {
        return true;
    }

    if !has_leading
        && matches!(seg_refs.first(), Some(&"crate" | &"super"))
        && matches!(
            seg_refs.as_slice(),
            [.., "verin", item] | [.., "verin", "prelude", item] if VERIN_ATTR_MACROS.contains(item)
        )
    {
        return true;
    }

    if !has_leading
        && let Some((base_id, rel_segs)) = graph.resolve_relative_root(mod_id, &seg_refs)
    {
        let mut frontier = BTreeSet::from([base_id]);
        for split in 0..rel_segs.len() {
            if frontier.iter().any(|&id| {
                graph.any_in_view(mod_id, id, |ns| {
                    scope_matches_verin_path(ns, false, &rel_segs[split..])
                })
            }) {
                return true;
            }
            let mut next = BTreeSet::new();
            for &id in &frontier {
                graph.visit_view(mod_id, id, |ns| {
                    if let Some(targets) = ns.mod_edges.get(rel_segs[split]) {
                        next.extend(targets.iter().copied());
                    }
                });
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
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
            return nested.iter().any(|item| meta_uses_verin(item, graph, mod_id));
        }
    }
    false
}

fn attrs_use_verin(attrs: &[syn::Attribute], graph: &VerinScopeGraph, mod_id: usize) -> bool {
    attrs.iter().any(|attr| meta_uses_verin(&attr.meta, graph, mod_id))
}

fn items_use_verin(items: &[syn::Item], graph: &mut VerinScopeGraph, mod_id: usize) -> bool {
    for item in items {
        if item_uses_verin(item, graph, mod_id) {
            return true;
        }
    }
    false
}

fn body_forwards_verin_metavar(
    stream: TokenStream,
    in_attr: bool,
    bindings: &BTreeMap<String, BTreeSet<String>>,
) -> bool {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                if body_forwards_verin_metavar(group.stream(), true, bindings) {
                    return true;
                }
                i += 2;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(group), ..]
                if p.as_char() == '#'
                    && bang.as_char() == '!'
                    && group.delimiter() == Delimiter::Bracket =>
            {
                if body_forwards_verin_metavar(group.stream(), true, bindings) {
                    return true;
                }
                i += 3;
                continue;
            }
            [TokenTree::Punct(dollar), TokenTree::Ident(var), ..] if dollar.as_char() == '$' => {
                let var_name = unraw_ident(var);
                if let Some(kinds) = bindings.get(&var_name)
                    && (in_attr
                        || kinds.iter().any(|k| {
                            matches!(
                                k.as_str(),
                                "tt" | "item" | "meta" | "stmt" | "block" | "expr" | "expr_2021"
                            )
                        }))
                {
                    return true;
                }
                i += 2;
                continue;
            }
            [TokenTree::Group(group), ..]
                if body_forwards_verin_metavar(group.stream(), in_attr, bindings) =>
            {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn macro_rules_forwards_verin_attrs(stream: TokenStream) -> bool {
    extract_macro_rules_arms(stream).into_iter().any(|(matcher, body)| {
        let mut bindings = BTreeMap::new();
        collect_matcher_metavars(matcher, &mut bindings);
        body_forwards_verin_metavar(body, false, &bindings)
    })
}

fn attr_tokens_use_verin(stream: TokenStream, graph: &VerinScopeGraph, mod_id: usize) -> bool {
    let normalized = rewrite_dollar_crate_tokens(stream);
    syn::parse2::<syn::Meta>(normalized).is_ok_and(|meta| meta_uses_verin(&meta, graph, mod_id))
}

fn tokens_use_verin(stream: TokenStream, graph: &mut VerinScopeGraph, mod_id: usize) -> bool {
    if let Ok(parsed) = syn::parse2::<syn::File>(stream.clone()) {
        let item_refs: Vec<&syn::Item> = parsed.items.iter().collect();
        return graph.with_item_scope(mod_id, &item_refs, |graph, local_id| {
            attrs_use_verin(&parsed.attrs, graph, local_id)
                || items_use_verin(&parsed.items, graph, local_id)
        });
    }

    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let local_bindings = collect_token_use_bindings(&tokens);
    if local_bindings.is_empty() {
        token_slice_uses_verin(&tokens, graph, mod_id)
    } else {
        graph.with_binding_scope(mod_id, local_bindings, |graph, local_id| {
            token_slice_uses_verin(&tokens, graph, local_id)
        })
    }
}

fn token_slice_uses_verin(
    tokens: &[TokenTree],
    graph: &mut VerinScopeGraph,
    mod_id: usize,
) -> bool {
    let mut idx = 0;
    while idx < tokens.len() {
        match &tokens[idx..] {
            [
                TokenTree::Ident(kw),
                TokenTree::Punct(bang),
                TokenTree::Ident(_name),
                TokenTree::Group(rules_group),
                ..,
            ] if unraw_ident(kw) == "macro_rules" && bang.as_char() == '!' => {
                if extract_macro_rules_expansion_bodies(rules_group.stream())
                    .into_iter()
                    .any(|body| tokens_use_verin(body, graph, mod_id))
                {
                    return true;
                }
                idx += 4;
                continue;
            }
            [TokenTree::Ident(id), TokenTree::Punct(bang), TokenTree::Group(_), ..]
                if bang.as_char() == '!'
                    && (matches!(unraw_ident(id).as_str(), "stringify" | "concat")
                        || ((idx < 2
                            || !matches!(
                                &tokens[idx - 2..idx],
                                [TokenTree::Punct(p1), TokenTree::Punct(p2)]
                                    if p1.as_char() == ':' && p2.as_char() == ':'
                            ))
                            && graph.is_non_forwarding_macro_name(&unraw_ident(id)))) =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                if attr_tokens_use_verin(group.stream(), graph, mod_id) {
                    return true;
                }
                idx += 2;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(group), ..]
                if p.as_char() == '#'
                    && bang.as_char() == '!'
                    && group.delimiter() == Delimiter::Bracket =>
            {
                if attr_tokens_use_verin(group.stream(), graph, mod_id) {
                    return true;
                }
                idx += 3;
                continue;
            }
            [TokenTree::Group(group), ..] if tokens_use_verin(group.stream(), graph, mod_id) => {
                return true;
            }
            _ => {}
        }
        idx += 1;
    }
    false
}

fn macro_uses_verin(mac: &syn::Macro, graph: &mut VerinScopeGraph, mod_id: usize) -> bool {
    if is_inert_macro_path(&mac.path) {
        return false;
    }
    if is_macro_rules_path(&mac.path) {
        return extract_macro_rules_expansion_bodies(mac.tokens.clone())
            .into_iter()
            .any(|body| tokens_use_verin(body, graph, mod_id));
    }
    if graph.is_non_forwarding_macro_path(&mac.path) {
        return false;
    }
    tokens_use_verin(mac.tokens.clone(), graph, mod_id)
}

struct VerinExprVisitor<'a> {
    graph: &'a mut VerinScopeGraph,
    mod_id: usize,
    found: bool,
}

impl<'ast> syn::visit::Visit<'ast> for VerinExprVisitor<'_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.found {
            return;
        }
        if block_uses_verin(block, self.graph, self.mod_id) {
            self.found = true;
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.found {
            return;
        }
        if macro_uses_verin(mac, self.graph, self.mod_id) {
            self.found = true;
        }
    }
}

fn expr_uses_verin(expr: &syn::Expr, graph: &mut VerinScopeGraph, mod_id: usize) -> bool {
    let mut visitor = VerinExprVisitor { graph, mod_id, found: false };
    syn::visit::visit_expr(&mut visitor, expr);
    visitor.found
}

fn stmts_use_verin(stmts: &[syn::Stmt], graph: &mut VerinScopeGraph, mod_id: usize) -> bool {
    for stmt in stmts {
        match stmt {
            syn::Stmt::Item(item) if item_uses_verin(item, graph, mod_id) => return true,
            syn::Stmt::Local(local) => {
                if attrs_use_verin(&local.attrs, graph, mod_id)
                    || local.init.as_ref().is_some_and(|init| {
                        expr_uses_verin(&init.expr, graph, mod_id)
                            || init
                                .diverge
                                .as_ref()
                                .is_some_and(|(_, expr)| expr_uses_verin(expr, graph, mod_id))
                    })
                {
                    return true;
                }
            }
            syn::Stmt::Expr(expr, _) if expr_uses_verin(expr, graph, mod_id) => return true,
            syn::Stmt::Macro(stmt_mac)
                if attrs_use_verin(&stmt_mac.attrs, graph, mod_id)
                    || macro_uses_verin(&stmt_mac.mac, graph, mod_id) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn block_uses_verin(block: &syn::Block, graph: &mut VerinScopeGraph, mod_id: usize) -> bool {
    let local_items: Vec<&syn::Item> = block
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            syn::Stmt::Item(item) => Some(item),
            _ => None,
        })
        .collect();
    if items_affect_local_scope(&local_items) {
        graph.with_item_scope(mod_id, &local_items, |graph, block_id| {
            stmts_use_verin(&block.stmts, graph, block_id)
        })
    } else {
        stmts_use_verin(&block.stmts, graph, mod_id)
    }
}

fn item_uses_verin(item: &syn::Item, graph: &mut VerinScopeGraph, mod_id: usize) -> bool {
    match item {
        syn::Item::Struct(s) => attrs_use_verin(&s.attrs, graph, mod_id),
        syn::Item::Enum(e) => attrs_use_verin(&e.attrs, graph, mod_id),
        syn::Item::Union(u) => attrs_use_verin(&u.attrs, graph, mod_id),
        syn::Item::Type(t) => attrs_use_verin(&t.attrs, graph, mod_id),
        syn::Item::Const(c) => {
            attrs_use_verin(&c.attrs, graph, mod_id) || expr_uses_verin(&c.expr, graph, mod_id)
        }
        syn::Item::Static(s) => {
            attrs_use_verin(&s.attrs, graph, mod_id) || expr_uses_verin(&s.expr, graph, mod_id)
        }
        syn::Item::Fn(f) => {
            attrs_use_verin(&f.attrs, graph, mod_id) || block_uses_verin(&f.block, graph, mod_id)
        }
        syn::Item::Macro(m) => {
            attrs_use_verin(&m.attrs, graph, mod_id) || macro_uses_verin(&m.mac, graph, mod_id)
        }
        syn::Item::Mod(m) => {
            if attrs_use_verin(&m.attrs, graph, mod_id) {
                return true;
            }
            if let Some((_, mod_items)) = &m.content {
                let name = unraw_ident(&m.ident);
                let child_mod_id =
                    graph.nodes[mod_id].inline_children.get(&name).copied().unwrap_or(mod_id);
                return items_use_verin(mod_items, graph, child_mod_id);
            }
            false
        }
        syn::Item::Impl(imp) => {
            attrs_use_verin(&imp.attrs, graph, mod_id)
                || imp.items.iter().any(|impl_item| match impl_item {
                    syn::ImplItem::Fn(f) => {
                        attrs_use_verin(&f.attrs, graph, mod_id)
                            || block_uses_verin(&f.block, graph, mod_id)
                    }
                    syn::ImplItem::Const(c) => {
                        attrs_use_verin(&c.attrs, graph, mod_id)
                            || expr_uses_verin(&c.expr, graph, mod_id)
                    }
                    syn::ImplItem::Type(t) => attrs_use_verin(&t.attrs, graph, mod_id),
                    syn::ImplItem::Macro(m) => {
                        attrs_use_verin(&m.attrs, graph, mod_id)
                            || macro_uses_verin(&m.mac, graph, mod_id)
                    }
                    _ => false,
                })
        }
        syn::Item::Trait(tr) => {
            attrs_use_verin(&tr.attrs, graph, mod_id)
                || tr.items.iter().any(|trait_item| match trait_item {
                    syn::TraitItem::Fn(f) => {
                        attrs_use_verin(&f.attrs, graph, mod_id)
                            || f.default
                                .as_ref()
                                .is_some_and(|b| block_uses_verin(b, graph, mod_id))
                    }
                    syn::TraitItem::Const(c) => {
                        attrs_use_verin(&c.attrs, graph, mod_id)
                            || c.default
                                .as_ref()
                                .is_some_and(|(_, e)| expr_uses_verin(e, graph, mod_id))
                    }
                    syn::TraitItem::Type(t) => attrs_use_verin(&t.attrs, graph, mod_id),
                    syn::TraitItem::Macro(m) => {
                        attrs_use_verin(&m.attrs, graph, mod_id)
                            || macro_uses_verin(&m.mac, graph, mod_id)
                    }
                    _ => false,
                })
        }
        _ => false,
    }
}

fn load_verin_module_files(
    graph: &mut VerinScopeGraph,
    mod_id: usize,
    items: &[syn::Item],
    path_attr_dir: &Path,
    submod_dir: &Path,
    visited_files: &mut BTreeSet<PathBuf>,
    loaded: &mut Vec<(usize, syn::File)>,
) -> Result<(), String> {
    let bindings = collect_item_use_bindings(items.iter());
    graph.nodes[mod_id].bindings.extend(bindings);
    for item in items {
        graph.record_item_macro_rules(item, None);
        let syn::Item::Mod(m) = item else {
            continue;
        };
        let name = unraw_ident(&m.ident);
        if let Some((_, mod_items)) = &m.content {
            let child_id = graph.nodes.len();
            graph.nodes.push(VerinModuleNode {
                parent: Some(mod_id),
                scope_base: None,
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            });
            graph.nodes[mod_id].inline_children.insert(name.clone(), child_id);
            graph.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
            if !matches!(m.vis, syn::Visibility::Inherited) {
                graph.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
            }
            let inner_dir = extract_mod_path_attr(&m.attrs)
                .map_or_else(|| submod_dir.join(&name), |rel| path_attr_dir.join(rel));
            load_verin_module_files(
                graph,
                child_id,
                mod_items,
                &inner_dir,
                &inner_dir,
                visited_files,
                loaded,
            )?;
        } else if let Some((mod_file, is_path_attr)) =
            resolve_out_of_line_mod_file(m, path_attr_dir, submod_dir)
        {
            let canonical = crate::canonical_or_original(&mod_file);
            if !visited_files.insert(canonical) {
                continue;
            }
            let content = fs::read_to_string(&mod_file)
                .map_err(|err| format!("failed to read `{}`: {err}", mod_file.display()))?;
            let parsed = syn::parse_file(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", mod_file.display()))?;
            let child_id = graph.nodes.len();
            graph.nodes.push(VerinModuleNode {
                parent: Some(mod_id),
                scope_base: None,
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            });
            graph.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
            if !matches!(m.vis, syn::Visibility::Inherited) {
                graph.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
            }
            let (child_path_dir, child_submod_dir) = module_search_dirs(&mod_file, is_path_attr);
            load_verin_module_files(
                graph,
                child_id,
                &parsed.items,
                &child_path_dir,
                &child_submod_dir,
                visited_files,
                loaded,
            )?;
            loaded.push((child_id, parsed));
        }
    }
    Ok(())
}

fn crate_src_uses_verin_macros(src_dir: &Path) -> Result<bool, String> {
    let mut rs_files = Vec::new();
    collect_files(src_dir, &mut rs_files)?;
    rs_files.sort();
    let rs_files: Vec<PathBuf> = rs_files
        .into_iter()
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("rs"))
        .collect();

    let mut visited_files = BTreeSet::new();
    let mut ordered_roots = Vec::new();
    for root_name in ["lib.rs", "main.rs"] {
        let candidate = src_dir.join(root_name);
        if candidate.is_file() {
            ordered_roots.push(candidate);
        }
    }
    for file in rs_files {
        if !ordered_roots.contains(&file) {
            ordered_roots.push(file);
        }
    }

    for entry_file in ordered_roots {
        let canonical = crate::canonical_or_original(&entry_file);
        if !visited_files.insert(canonical) {
            continue;
        }
        let content = fs::read_to_string(&entry_file)
            .map_err(|err| format!("failed to read `{}`: {err}", entry_file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", entry_file.display()))?;
        let mut graph = VerinScopeGraph {
            nodes: vec![VerinModuleNode {
                parent: None,
                scope_base: None,
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            }],
            macro_forwards: BTreeMap::new(),
        };
        let (path_dir, submod_dir) = module_search_dirs(&entry_file, false);
        let mut loaded = Vec::new();
        load_verin_module_files(
            &mut graph,
            0,
            &parsed.items,
            &path_dir,
            &submod_dir,
            &mut visited_files,
            &mut loaded,
        )?;
        graph.solve_fixpoint();
        if attrs_use_verin(&parsed.attrs, &graph, 0)
            || items_use_verin(&parsed.items, &mut graph, 0)
        {
            return Ok(true);
        }
        for (child_id, child_file) in &loaded {
            if attrs_use_verin(&child_file.attrs, &graph, *child_id)
                || items_use_verin(&child_file.items, &mut graph, *child_id)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(crate) fn source_uses_verin_macros(source: &str) -> Result<bool, String> {
    let parsed = syn::parse_file(source).map_err(|err| err.to_string())?;
    let mut graph = VerinScopeGraph::from_items(&parsed.items);
    Ok(attrs_use_verin(&parsed.attrs, &graph, 0) || items_use_verin(&parsed.items, &mut graph, 0))
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/verin_verus.rs"]
mod proptests;
