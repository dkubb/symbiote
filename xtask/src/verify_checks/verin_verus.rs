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
    resolve_out_of_line_mod_file, rewrite_dollar_crate_tokens, unraw_ident,
};
use super::verin_pin::parse_crate_verus_manifest;

/// Inherited-debt allow-list of workspace packages using `#[verin::...]` macros
/// that have not yet enabled `[package.metadata.verus] verify = true`.
///
/// `origin_task`: `T-AUDIT-VERIN` (commit `278de4ce`).
/// `Revisit when:` `apps/symbiote` and `crates/symbiote-adapter-llm` enable
/// `[package.metadata.verus] verify = true` (this shrinking ratchet fails
/// automatically once any entry becomes stale).
const UNVERIFIED_VERIN_CRATE_ALLOWLIST: &[&str] = &["apps/symbiote", "crates/symbiote-adapter-llm"];

/// Enforce that every workspace crate or app defining `#[verin::domain]`,
/// `#[verin::model]`, or `#[verin::closed_set]` enables Verus verification
/// (`[package.metadata.verus] verify = true`), using a shrinking allow-list for
/// inherited debt and failing when any allow-list entry becomes stale.
pub(crate) fn check_verin_crates_enable_verus(repo_root: &Path) -> Result<(), String> {
    check_verin_crates_enable_verus_with_allowlist(repo_root, UNVERIFIED_VERIN_CRATE_ALLOWLIST)
}

pub(super) fn check_verin_crates_enable_verus_with_allowlist(
    repo_root: &Path,
    allowlist: &[&str],
) -> Result<(), String> {
    let allowlist_set: BTreeSet<&str> = allowlist.iter().copied().collect();
    let mut observed_debt = BTreeSet::new();

    for root in ["crates", "apps"] {
        let root_dir = repo_root.join(root);
        if !root_dir.is_dir() {
            continue;
        }
        let mut pkg_dirs = Vec::new();
        let entries = fs::read_dir(&root_dir)
            .map_err(|err| format!("failed to read `{}`: {err}", root_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read package entry: {err}"))?;
            let path = entry.path();
            if path.is_dir() && path.join("Cargo.toml").is_file() {
                pkg_dirs.push(path);
            }
        }
        pkg_dirs.sort();

        for pkg_dir in pkg_dirs {
            let Some(dir_name) = pkg_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let rel_key = format!("{root}/{dir_name}");
            let src_dir = pkg_dir.join("src");
            let uses_verin = crate_src_uses_verin_macros(&src_dir)?;

            if !uses_verin {
                continue;
            }

            let manifest_path = pkg_dir.join("Cargo.toml");
            let manifest_content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            let parsed = parse_crate_verus_manifest(&manifest_content, &toml::Table::new())
                .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;

            if !parsed.verus_verified {
                if allowlist_set.contains(rel_key.as_str()) {
                    observed_debt.insert(rel_key);
                } else {
                    return Err(format!(
                        "`{rel_key}` defines `#[verin::...]` types without `[package.metadata.verus] verify = true` in `{}`",
                        manifest_path.display(),
                    ));
                }
            }
        }
    }

    for &allowed in allowlist {
        if !observed_debt.contains(allowed) {
            return Err(format!(
                "stale UNVERIFIED_VERIN_CRATE_ALLOWLIST entry `{allowed}`: remove it from `xtask/src/verify_checks/verin_verus.rs` to tighten the ratchet"
            ));
        }
    }

    Ok(())
}

const VERIN_ATTR_MACROS: &[&str] = &["domain", "model", "closed_set"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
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

#[derive(Debug, Clone, Default)]
struct VerinModuleNode {
    parent: Option<usize>,
    bindings: Vec<SynUseBinding>,
    scope: VerinNs,
    exports: VerinNs,
    inline_children: BTreeMap<String, usize>,
}

#[derive(Debug, Clone)]
struct VerinScopeGraph {
    nodes: Vec<VerinModuleNode>,
    macro_forwards: BTreeMap<String, bool>,
}

impl VerinScopeGraph {
    #[cfg(test)]
    fn from_items(items: &[syn::Item]) -> Self {
        let mut graph = Self {
            nodes: vec![VerinModuleNode {
                parent: None,
                bindings: Vec::new(),
                scope: VerinNs::with_root_verin(),
                exports: VerinNs::default(),
                inline_children: BTreeMap::new(),
            }],
            macro_forwards: BTreeMap::new(),
        };
        let item_refs: Vec<&syn::Item> = items.iter().collect();
        graph.register_module_items(0, &item_refs);
        graph.solve_fixpoint();
        graph
    }

    fn record_macro_rules(&mut self, name: &str, body: TokenStream) {
        let forwards = macro_rules_forwards_verin_attrs(body);
        self.macro_forwards
            .entry(name.to_owned())
            .and_modify(|existing| *existing |= forwards)
            .or_insert(forwards);
    }

    fn record_macro_rules_in_tokens(&mut self, stream: TokenStream) {
        let tokens: Vec<TokenTree> = stream.into_iter().collect();
        let mut idx = 0;
        while idx < tokens.len() {
            match &tokens[idx..] {
                [
                    TokenTree::Ident(kw),
                    TokenTree::Punct(bang),
                    TokenTree::Ident(name),
                    TokenTree::Group(rules_group),
                    ..,
                ] if unraw_ident(kw) == "macro_rules" && bang.as_char() == '!' => {
                    self.record_macro_rules(&unraw_ident(name), rules_group.stream());
                    idx += 4;
                    continue;
                }
                [TokenTree::Group(group), ..] => {
                    self.record_macro_rules_in_tokens(group.stream());
                }
                _ => {}
            }
            idx += 1;
        }
    }

    fn record_item_macro_rules(&mut self, item: &syn::Item) {
        if let syn::Item::Macro(m) = item {
            if is_macro_rules_path(&m.mac.path)
                && let Some(ident) = &m.ident
            {
                self.record_macro_rules(&unraw_ident(ident), m.mac.tokens.clone());
            } else if !is_inert_macro_path(&m.mac.path) {
                self.record_macro_rules_in_tokens(m.mac.tokens.clone());
            }
        }
    }

    fn is_non_forwarding_macro_path(&self, path: &syn::Path) -> bool {
        path.leading_colon.is_none()
            && path.segments.len() == 1
            && self
                .macro_forwards
                .get(&unraw_ident(&path.segments[0].ident))
                .is_some_and(|&forwards| !forwards)
    }

    fn is_non_forwarding_macro_name(&self, name: &str) -> bool {
        self.macro_forwards.get(name).is_some_and(|&forwards| !forwards)
    }

    fn register_module_items(&mut self, mod_id: usize, items: &[&syn::Item]) {
        let bindings = collect_item_use_bindings(items.iter().copied());
        self.nodes[mod_id].bindings.extend(bindings);
        for &item in items {
            self.record_item_macro_rules(item);
            if let syn::Item::Mod(m) = item
                && let Some((_, mod_items)) = &m.content
            {
                let name = unraw_ident(&m.ident);
                let child_id = self.nodes.len();
                self.nodes.push(VerinModuleNode {
                    parent: Some(mod_id),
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
                self.register_module_items(child_id, &child_refs);
            }
        }
    }

    fn fork_with_items(&self, enclosing: usize, items: &[&syn::Item]) -> (Self, usize) {
        let mut forked = self.clone();
        let block_id = forked.nodes.len();
        let parent = forked.nodes[enclosing].parent;
        let scope = forked.nodes[enclosing].scope.clone();
        forked.nodes.push(VerinModuleNode {
            parent,
            bindings: Vec::new(),
            scope,
            exports: VerinNs::default(),
            inline_children: BTreeMap::new(),
        });
        forked.register_module_items(block_id, items);
        forked.solve_fixpoint_from(block_id);
        (forked, block_id)
    }

    fn fork_with_bindings(&self, enclosing: usize, bindings: Vec<SynUseBinding>) -> (Self, usize) {
        let mut forked = self.clone();
        let local_id = forked.nodes.len();
        let parent = forked.nodes[enclosing].parent;
        let scope = forked.nodes[enclosing].scope.clone();
        forked.nodes.push(VerinModuleNode {
            parent,
            bindings,
            scope,
            exports: VerinNs::default(),
            inline_children: BTreeMap::new(),
        });
        forked.solve_fixpoint_from(local_id);
        (forked, local_id)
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

    fn view_ns(&self, viewer: usize, target: usize) -> &VerinNs {
        if self.is_self_or_ancestor(target, viewer) {
            &self.nodes[target].scope
        } else {
            &self.nodes[target].exports
        }
    }

    fn walk_super(&self, mut mod_id: usize, count: usize) -> Option<usize> {
        for _ in 0..count {
            mod_id = self.nodes[mod_id].parent?;
        }
        Some(mod_id)
    }

    fn solve_fixpoint(&mut self) {
        self.solve_fixpoint_from(0);
    }

    fn solve_fixpoint_from(&mut self, start_mod: usize) {
        loop {
            let mut changed = false;
            for mod_id in start_mod..self.nodes.len() {
                let bindings = self.nodes[mod_id].bindings.clone();
                for binding in &bindings {
                    let delta = self.eval_binding(mod_id, binding);
                    if self.nodes[mod_id].scope.merge_from(&delta) {
                        changed = true;
                    }
                    if binding.is_exported && self.nodes[mod_id].exports.merge_from(&delta) {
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
            if let [head, rest @ ..] = segs.as_slice()
                && let Some(targets) = self.nodes[mod_id].scope.mod_edges.get(*head)
            {
                self.eval_from_nodes(mod_id, targets.clone(), rest, local_name, &mut delta);
                eval_verin_unresolved_suffix_fallback(rest, local_name, &mut delta);
                return delta;
            }
        }
        eval_direct_verin_binding(
            &self.nodes[mod_id].scope,
            binding.leading_colon,
            &segs,
            local_name,
            &mut delta,
        );
        delta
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
                            delta.merge_from(self.view_ns(viewer, id));
                        }
                    }
                    return;
                }
                [name] => {
                    for &id in &frontier {
                        let source = self.view_ns(viewer, id);
                        eval_verin_leaf_in_ns(source, name, local_name, delta);
                        if let Some(targets) = source.mod_edges.get(*name) {
                            for &target in targets {
                                if let Some(alias) = local_name {
                                    delta.insert_mod_edge(alias, target);
                                } else {
                                    delta.merge_from(self.view_ns(viewer, target));
                                }
                            }
                        }
                    }
                    return;
                }
                [head, tail @ ..] => {
                    for &id in &frontier {
                        let source = self.view_ns(viewer, id);
                        eval_verin_multi_in_ns(source, rest, local_name, delta);
                    }
                    let mut next = BTreeSet::new();
                    for &id in &frontier {
                        if let Some(targets) = self.view_ns(viewer, id).mod_edges.get(*head) {
                            next.extend(targets.iter().copied());
                        }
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
        [root, item] if source.crates.contains(*root) && VERIN_ATTR_MACROS.contains(item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [root, "prelude", item]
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

fn eval_direct_verin_binding(
    lookup: &VerinNs,
    leading_colon: bool,
    segs: &[&str],
    local_name: Option<&str>,
    delta: &mut VerinNs,
) {
    let is_verin_root = |root: &str| {
        if leading_colon { root == "verin" } else { lookup.crates.contains(root) }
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
        [root, item] if is_verin_root(root) && VERIN_ATTR_MACROS.contains(item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [root, "prelude", item] if is_verin_root(root) && VERIN_ATTR_MACROS.contains(item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [pre] if !leading_colon && lookup.preludes.contains(*pre) => {
            if let Some(alias) = local_name {
                delta.preludes.insert(alias.to_owned());
            } else {
                delta.insert_all_attrs();
            }
        }
        [pre, item]
            if !leading_colon
                && lookup.preludes.contains(*pre)
                && VERIN_ATTR_MACROS.contains(item) =>
        {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        [item] if !leading_colon && lookup.attrs.contains(*item) => {
            if let Some(alias) = local_name {
                delta.attrs.insert(alias.to_owned());
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
struct VerinEnv<'a> {
    graph: &'a VerinScopeGraph,
    mod_id: usize,
}

impl VerinEnv<'_> {
    fn resolve_relative_root<'b>(self, segs: &'b [&'b str]) -> Option<(usize, &'b [&'b str])> {
        if let ["crate", rest @ ..] = segs {
            return Some((0, rest));
        }
        if let ["self", rest @ ..] = segs {
            return Some((self.mod_id, rest));
        }
        let super_count = segs.iter().take_while(|&&seg| seg == "super").count();
        if super_count > 0 {
            let target = self.graph.walk_super(self.mod_id, super_count)?;
            return Some((target, &segs[super_count..]));
        }
        Some((self.mod_id, segs))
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

fn meta_uses_verin(meta: &syn::Meta, env: VerinEnv<'_>) -> bool {
    let path = meta.path();
    let has_leading = path.leading_colon.is_some();
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();

    if scope_matches_verin_path(&env.graph.nodes[env.mod_id].scope, has_leading, &seg_refs) {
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

    if !has_leading && let Some((base_id, rel_segs)) = env.resolve_relative_root(&seg_refs) {
        let mut frontier = BTreeSet::from([base_id]);
        for split in 0..rel_segs.len() {
            if frontier.iter().any(|&id| {
                scope_matches_verin_path(
                    env.graph.view_ns(env.mod_id, id),
                    false,
                    &rel_segs[split..],
                )
            }) {
                return true;
            }
            let mut next = BTreeSet::new();
            for &id in &frontier {
                if let Some(targets) =
                    env.graph.view_ns(env.mod_id, id).mod_edges.get(rel_segs[split])
                {
                    next.extend(targets.iter().copied());
                }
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
            return nested.iter().any(|item| meta_uses_verin(item, env));
        }
    }
    false
}

fn attrs_use_verin(attrs: &[syn::Attribute], env: VerinEnv<'_>) -> bool {
    attrs.iter().any(|attr| meta_uses_verin(&attr.meta, env))
}

fn items_use_verin(items: &[syn::Item], env: VerinEnv<'_>) -> bool {
    for item in items {
        if item_uses_verin(item, env) {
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

fn attr_tokens_use_verin(stream: TokenStream, env: VerinEnv<'_>) -> bool {
    let normalized = rewrite_dollar_crate_tokens(stream);
    syn::parse2::<syn::Meta>(normalized).is_ok_and(|meta| meta_uses_verin(&meta, env))
}

fn tokens_use_verin(stream: TokenStream, enclosing: VerinEnv<'_>) -> bool {
    if let Ok(parsed) = syn::parse2::<syn::File>(stream.clone()) {
        let item_refs: Vec<&syn::Item> = parsed.items.iter().collect();
        let (forked, local_id) = enclosing.graph.fork_with_items(enclosing.mod_id, &item_refs);
        let env = VerinEnv { graph: &forked, mod_id: local_id };
        return attrs_use_verin(&parsed.attrs, env) || items_use_verin(&parsed.items, env);
    }

    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let local_bindings = collect_token_use_bindings(&tokens);
    let forked_storage;
    let env = if local_bindings.is_empty() {
        enclosing
    } else {
        let (forked, local_id) =
            enclosing.graph.fork_with_bindings(enclosing.mod_id, local_bindings);
        forked_storage = forked;
        VerinEnv { graph: &forked_storage, mod_id: local_id }
    };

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
                    .any(|body| tokens_use_verin(body, env))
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
                            && env.graph.is_non_forwarding_macro_name(&unraw_ident(id)))) =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                if attr_tokens_use_verin(group.stream(), env) {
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
                if attr_tokens_use_verin(group.stream(), env) {
                    return true;
                }
                idx += 3;
                continue;
            }
            [TokenTree::Group(group), ..] if tokens_use_verin(group.stream(), env) => {
                return true;
            }
            _ => {}
        }
        idx += 1;
    }
    false
}

fn macro_uses_verin(mac: &syn::Macro, enclosing: VerinEnv<'_>) -> bool {
    if is_inert_macro_path(&mac.path) {
        return false;
    }
    if is_macro_rules_path(&mac.path) {
        return extract_macro_rules_expansion_bodies(mac.tokens.clone())
            .into_iter()
            .any(|body| tokens_use_verin(body, enclosing));
    }
    if enclosing.graph.is_non_forwarding_macro_path(&mac.path) {
        return false;
    }
    tokens_use_verin(mac.tokens.clone(), enclosing)
}

struct VerinExprVisitor<'a> {
    env: VerinEnv<'a>,
    found: bool,
}

impl<'ast> syn::visit::Visit<'ast> for VerinExprVisitor<'_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.found {
            return;
        }
        if block_uses_verin(block, self.env) {
            self.found = true;
        }
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.found {
            return;
        }
        if item_uses_verin(item, self.env) {
            self.found = true;
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.found {
            return;
        }
        if macro_uses_verin(mac, self.env) {
            self.found = true;
        }
    }
}

fn expr_uses_verin(expr: &syn::Expr, env: VerinEnv<'_>) -> bool {
    let mut visitor = VerinExprVisitor { env, found: false };
    syn::visit::visit_expr(&mut visitor, expr);
    visitor.found
}

fn block_uses_verin(block: &syn::Block, enclosing: VerinEnv<'_>) -> bool {
    let local_items: Vec<&syn::Item> = block
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            syn::Stmt::Item(item) => Some(item),
            _ => None,
        })
        .collect();
    let forked_storage;
    let env = if items_affect_local_scope(&local_items) {
        let (forked, block_id) = enclosing.graph.fork_with_items(enclosing.mod_id, &local_items);
        forked_storage = forked;
        VerinEnv { graph: &forked_storage, mod_id: block_id }
    } else {
        enclosing
    };
    for stmt in &block.stmts {
        match stmt {
            syn::Stmt::Item(item) if item_uses_verin(item, env) => return true,
            syn::Stmt::Local(local) => {
                if attrs_use_verin(&local.attrs, env)
                    || local.init.as_ref().is_some_and(|init| {
                        expr_uses_verin(&init.expr, env)
                            || init
                                .diverge
                                .as_ref()
                                .is_some_and(|(_, expr)| expr_uses_verin(expr, env))
                    })
                {
                    return true;
                }
            }
            syn::Stmt::Expr(expr, _) if expr_uses_verin(expr, env) => return true,
            syn::Stmt::Macro(stmt_mac)
                if attrs_use_verin(&stmt_mac.attrs, env)
                    || macro_uses_verin(&stmt_mac.mac, env) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn item_uses_verin(item: &syn::Item, env: VerinEnv<'_>) -> bool {
    match item {
        syn::Item::Struct(s) => attrs_use_verin(&s.attrs, env),
        syn::Item::Enum(e) => attrs_use_verin(&e.attrs, env),
        syn::Item::Union(u) => attrs_use_verin(&u.attrs, env),
        syn::Item::Type(t) => attrs_use_verin(&t.attrs, env),
        syn::Item::Const(c) => attrs_use_verin(&c.attrs, env) || expr_uses_verin(&c.expr, env),
        syn::Item::Static(s) => attrs_use_verin(&s.attrs, env) || expr_uses_verin(&s.expr, env),
        syn::Item::Fn(f) => attrs_use_verin(&f.attrs, env) || block_uses_verin(&f.block, env),
        syn::Item::Macro(m) => attrs_use_verin(&m.attrs, env) || macro_uses_verin(&m.mac, env),
        syn::Item::Mod(m) => {
            if attrs_use_verin(&m.attrs, env) {
                return true;
            }
            if let Some((_, mod_items)) = &m.content {
                let name = unraw_ident(&m.ident);
                if let Some(&child_id) = env.graph.nodes[env.mod_id].inline_children.get(&name) {
                    let child_env = VerinEnv { graph: env.graph, mod_id: child_id };
                    return items_use_verin(mod_items, child_env);
                }
            }
            false
        }
        syn::Item::Impl(imp) => {
            attrs_use_verin(&imp.attrs, env)
                || imp.items.iter().any(|impl_item| match impl_item {
                    syn::ImplItem::Fn(f) => {
                        attrs_use_verin(&f.attrs, env) || block_uses_verin(&f.block, env)
                    }
                    syn::ImplItem::Const(c) => {
                        attrs_use_verin(&c.attrs, env) || expr_uses_verin(&c.expr, env)
                    }
                    syn::ImplItem::Type(t) => attrs_use_verin(&t.attrs, env),
                    syn::ImplItem::Macro(m) => {
                        attrs_use_verin(&m.attrs, env) || macro_uses_verin(&m.mac, env)
                    }
                    _ => false,
                })
        }
        syn::Item::Trait(tr) => {
            attrs_use_verin(&tr.attrs, env)
                || tr.items.iter().any(|trait_item| match trait_item {
                    syn::TraitItem::Fn(f) => {
                        attrs_use_verin(&f.attrs, env)
                            || f.default.as_ref().is_some_and(|b| block_uses_verin(b, env))
                    }
                    syn::TraitItem::Const(c) => {
                        attrs_use_verin(&c.attrs, env)
                            || c.default.as_ref().is_some_and(|(_, e)| expr_uses_verin(e, env))
                    }
                    syn::TraitItem::Type(t) => attrs_use_verin(&t.attrs, env),
                    syn::TraitItem::Macro(m) => {
                        attrs_use_verin(&m.attrs, env) || macro_uses_verin(&m.mac, env)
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
        graph.record_item_macro_rules(item);
        let syn::Item::Mod(m) = item else {
            continue;
        };
        let name = unraw_ident(&m.ident);
        if let Some((_, mod_items)) = &m.content {
            let child_id = graph.nodes.len();
            graph.nodes.push(VerinModuleNode {
                parent: Some(mod_id),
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
            let canonical = fs::canonicalize(&mod_file).unwrap_or_else(|_| mod_file.clone());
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
        let canonical = fs::canonicalize(&entry_file).unwrap_or_else(|_| entry_file.clone());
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
        let root_env = VerinEnv { graph: &graph, mod_id: 0 };
        if attrs_use_verin(&parsed.attrs, root_env) || items_use_verin(&parsed.items, root_env) {
            return Ok(true);
        }
        for (child_id, child_file) in &loaded {
            let child_env = VerinEnv { graph: &graph, mod_id: *child_id };
            if attrs_use_verin(&child_file.attrs, child_env)
                || items_use_verin(&child_file.items, child_env)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
pub(super) fn source_uses_verin_macros(source: &str) -> Result<bool, String> {
    let parsed = syn::parse_file(source).map_err(|err| err.to_string())?;
    let graph = VerinScopeGraph::from_items(&parsed.items);
    let root_env = VerinEnv { graph: &graph, mod_id: 0 };
    Ok(attrs_use_verin(&parsed.attrs, root_env) || items_use_verin(&parsed.items, root_env))
}
