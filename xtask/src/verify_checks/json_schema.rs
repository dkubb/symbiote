//! Enforcement that every manual generic `impl<...> JsonSchema` overrides
//! `fn schema_id()` unconditionally.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, TokenStream, TokenTree};

use crate::collect_files;

use super::syn_helpers::{
    SynUseBinding, collect_item_use_bindings, collect_matcher_metavars, collect_token_use_bindings,
    extract_macro_rules_arms, extract_macro_rules_expansion_bodies, extract_mod_path_attr,
    is_inert_macro_path, is_macro_rules_path, items_affect_local_scope, module_search_dirs,
    resolve_out_of_line_mod_file, unraw_ident, visit_item_macro_rules,
};

/// Enforce that every manual generic `impl<...> ... JsonSchema for ...` in
/// `crates/` and `apps/` overrides `fn schema_id()` unconditionally so
/// distinct type parameterizations never collide on a shared constant `$defs`
/// identity.
pub(crate) fn check_generic_json_schema_id(repo_root: &Path) -> Result<(), String> {
    for root in ["crates", "apps"] {
        let root_dir = repo_root.join(root);
        let mut files = Vec::new();
        collect_files(&root_dir, &mut files)?;
        files.sort();
        let rs_files: Vec<PathBuf> = files
            .into_iter()
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("rs"))
            .collect();

        let mut ordered = Vec::new();
        for file in &rs_files {
            if matches!(file.file_name().and_then(|n| n.to_str()), Some("lib.rs" | "main.rs")) {
                ordered.push(file.clone());
            }
        }
        for file in rs_files {
            if !ordered.contains(&file) {
                ordered.push(file);
            }
        }

        let mut visited_files = BTreeSet::new();
        for entry_file in ordered {
            let canonical = crate::canonical_or_original(&entry_file);
            if !visited_files.insert(canonical) {
                continue;
            }
            let content = fs::read_to_string(&entry_file)
                .map_err(|err| format!("failed to read `{}`: {err}", entry_file.display()))?;
            let parsed = syn::parse_file(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", entry_file.display()))?;
            let mut graph = JsonSchemaScopeGraph {
                nodes: vec![JsonSchemaModuleNode {
                    parent: None,
                    scope_base: None,
                    bindings: Vec::new(),
                    scope: JsonSchemaNs::with_root_schemars(),
                    exports: JsonSchemaNs::default(),
                    inline_children: BTreeMap::new(),
                }],
                macro_forwards: BTreeMap::new(),
            };
            let (path_dir, submod_dir) = module_search_dirs(&entry_file, false);
            let mut loaded = Vec::new();
            load_json_schema_module_files(
                &mut graph,
                0,
                &parsed.items,
                &path_dir,
                &submod_dir,
                &mut visited_files,
                &mut loaded,
            )?;
            graph.solve_fixpoint();
            if let Some(line) = find_missing_schema_id_in_items(&parsed.items, &mut graph, 0) {
                return Err(format!(
                    "generic `JsonSchema` impl missing unconditional `fn schema_id` in `{}:{line}`",
                    entry_file.display(),
                ));
            }
            for (child_id, child_path, child_file) in &loaded {
                if let Some(line) =
                    find_missing_schema_id_in_items(&child_file.items, &mut graph, *child_id)
                {
                    return Err(format!(
                        "generic `JsonSchema` impl missing unconditional `fn schema_id` in `{}:{line}`",
                        child_path.display(),
                    ));
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct JsonSchemaNs {
    crates: BTreeSet<String>,
    traits: BTreeSet<String>,
    mod_edges: BTreeMap<String, BTreeSet<usize>>,
}

impl JsonSchemaNs {
    fn with_root_schemars() -> Self {
        Self {
            crates: BTreeSet::from(["schemars".to_owned()]),
            traits: BTreeSet::from(["JsonSchema".to_owned()]),
            mod_edges: BTreeMap::new(),
        }
    }

    fn insert_mod_edge(&mut self, name: &str, target: usize) -> bool {
        self.mod_edges.entry(name.to_owned()).or_default().insert(target)
    }

    fn merge_from(&mut self, other: &Self) -> bool {
        let mut changed = false;
        for item in &other.crates {
            changed |= self.crates.insert(item.clone());
        }
        for item in &other.traits {
            changed |= self.traits.insert(item.clone());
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
struct JsonSchemaModuleNode {
    parent: Option<usize>,
    scope_base: Option<usize>,
    bindings: Vec<SynUseBinding>,
    scope: JsonSchemaNs,
    exports: JsonSchemaNs,
    inline_children: BTreeMap<String, usize>,
}

struct JsonSchemaScopeCheckpoint {
    nodes_len: usize,
    saved_macros: Vec<(String, Option<bool>)>,
}

#[derive(Debug)]
struct JsonSchemaScopeGraph {
    nodes: Vec<JsonSchemaModuleNode>,
    macro_forwards: BTreeMap<String, bool>,
}

impl JsonSchemaScopeGraph {
    #[cfg(test)]
    fn from_items(items: &[syn::Item]) -> Self {
        let mut graph = Self {
            nodes: vec![JsonSchemaModuleNode {
                parent: None,
                scope_base: None,
                bindings: Vec::new(),
                scope: JsonSchemaNs::with_root_schemars(),
                exports: JsonSchemaNs::default(),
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
        let forwards = macro_rules_forwards_json_schema_impl(body);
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
                self.nodes.push(JsonSchemaModuleNode {
                    parent: Some(mod_id),
                    scope_base: None,
                    bindings: Vec::new(),
                    scope: JsonSchemaNs::with_root_schemars(),
                    exports: JsonSchemaNs::default(),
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
    ) -> (JsonSchemaScopeCheckpoint, usize) {
        let nodes_len = self.nodes.len();
        let mut saved_macros = Vec::new();
        let parent = self.nodes[enclosing].parent;
        self.nodes.push(JsonSchemaModuleNode {
            parent,
            scope_base: Some(enclosing),
            bindings: Vec::new(),
            scope: JsonSchemaNs::default(),
            exports: JsonSchemaNs::default(),
            inline_children: BTreeMap::new(),
        });
        self.register_module_items(nodes_len, items, Some(&mut saved_macros));
        self.solve_fixpoint_from(nodes_len);
        (JsonSchemaScopeCheckpoint { nodes_len, saved_macros }, nodes_len)
    }

    fn push_scope_with_bindings(
        &mut self,
        enclosing: usize,
        bindings: Vec<SynUseBinding>,
    ) -> (JsonSchemaScopeCheckpoint, usize) {
        let nodes_len = self.nodes.len();
        let parent = self.nodes[enclosing].parent;
        self.nodes.push(JsonSchemaModuleNode {
            parent,
            scope_base: Some(enclosing),
            bindings,
            scope: JsonSchemaNs::default(),
            exports: JsonSchemaNs::default(),
            inline_children: BTreeMap::new(),
        });
        self.solve_fixpoint_from(nodes_len);
        (JsonSchemaScopeCheckpoint { nodes_len, saved_macros: Vec::new() }, nodes_len)
    }

    fn pop_scope(&mut self, checkpoint: JsonSchemaScopeCheckpoint) {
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

    fn any_in_scope(
        &self,
        mut mod_id: usize,
        mut predicate: impl FnMut(&JsonSchemaNs) -> bool,
    ) -> bool {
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
        mut predicate: impl FnMut(&JsonSchemaNs) -> bool,
    ) -> bool {
        if self.is_self_or_ancestor(target, viewer) {
            self.any_in_scope(target, predicate)
        } else {
            predicate(&self.nodes[target].exports)
        }
    }

    fn visit_scope(&self, mut mod_id: usize, mut visit: impl FnMut(&JsonSchemaNs)) {
        loop {
            visit(&self.nodes[mod_id].scope);
            let Some(base) = self.nodes[mod_id].scope_base else {
                return;
            };
            mod_id = base;
        }
    }

    fn visit_view(&self, viewer: usize, target: usize, mut visit: impl FnMut(&JsonSchemaNs)) {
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

    fn eval_binding(&self, mod_id: usize, binding: &SynUseBinding) -> JsonSchemaNs {
        let mut delta = JsonSchemaNs::default();
        let segs: Vec<&str> = binding.path.iter().map(String::as_str).collect();
        let local_name = binding.local_name.as_deref();
        if !binding.leading_colon {
            if let ["crate", rest @ ..] = segs.as_slice() {
                self.eval_from_nodes(mod_id, BTreeSet::from([0]), rest, local_name, &mut delta);
                record_unresolved_json_schema_alias(rest, local_name, &mut delta);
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
                record_unresolved_json_schema_alias(rest, local_name, &mut delta);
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
                record_unresolved_json_schema_alias(&segs[super_count..], local_name, &mut delta);
                return delta;
            }
            if let Some(targets) = segs.first().and_then(|head| self.scope_mod_edges(mod_id, head))
            {
                let rest = &segs[1..];
                self.eval_from_nodes(mod_id, targets, rest, local_name, &mut delta);
                record_unresolved_json_schema_alias(rest, local_name, &mut delta);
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
        delta: &mut JsonSchemaNs,
    ) {
        let Some(alias) = local_name else {
            return;
        };
        let is_schemars_root = |root: &str| {
            if leading_colon {
                root == "schemars"
            } else {
                self.any_in_scope(mod_id, |ns| ns.crates.contains(root))
            }
        };
        match segs {
            [root] if is_schemars_root(root) => {
                delta.crates.insert(alias.to_owned());
            }
            [root, "JsonSchema"] if is_schemars_root(root) => {
                delta.traits.insert(alias.to_owned());
            }
            [.., "JsonSchema"] => {
                delta.traits.insert(alias.to_owned());
            }
            [item]
                if !leading_colon && self.any_in_scope(mod_id, |ns| ns.traits.contains(*item)) =>
            {
                delta.traits.insert(alias.to_owned());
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
        delta: &mut JsonSchemaNs,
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
                            if let Some(alias) = local_name {
                                if source.crates.contains(*name) {
                                    delta.crates.insert(alias.to_owned());
                                }
                                if source.traits.contains(*name) {
                                    delta.traits.insert(alias.to_owned());
                                }
                            }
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
                    if let [root, "JsonSchema"] = rest
                        && let Some(alias) = local_name
                    {
                        for &id in &frontier {
                            if self.any_in_view(viewer, id, |ns| ns.crates.contains(*root)) {
                                delta.traits.insert(alias.to_owned());
                            }
                        }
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

fn record_unresolved_json_schema_alias(
    segs: &[&str],
    local_name: Option<&str>,
    delta: &mut JsonSchemaNs,
) {
    if let Some(alias) = local_name
        && matches!(segs, [.., "JsonSchema"])
    {
        delta.traits.insert(alias.to_owned());
    }
}

fn path_segments_are_json_schema(
    leading_colon: bool,
    segs: &[&str],
    graph: &JsonSchemaScopeGraph,
    mod_id: usize,
) -> bool {
    if segs.last().copied() == Some("JsonSchema") {
        return true;
    }
    if !leading_colon {
        if let [single] = segs {
            return graph.any_in_scope(mod_id, |ns| ns.traits.contains(*single));
        }
        if let Some((base_id, rel_segs)) = graph.resolve_relative_root(mod_id, segs) {
            let mut frontier = BTreeSet::from([base_id]);
            for split in 0..rel_segs.len() {
                let tail = &rel_segs[split..];
                if let [leaf] = tail
                    && frontier
                        .iter()
                        .any(|&id| graph.any_in_view(mod_id, id, |ns| ns.traits.contains(*leaf)))
                {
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
    }
    false
}

fn path_is_json_schema(path: &syn::Path, graph: &JsonSchemaScopeGraph, mod_id: usize) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    path_segments_are_json_schema(path.leading_colon.is_some(), &seg_refs, graph, mod_id)
}

fn tokens_contain_cfg_ident(stream: TokenStream) -> bool {
    for tt in stream {
        match tt {
            TokenTree::Ident(id) if matches!(unraw_ident(&id).as_str(), "cfg" | "cfg_attr") => {
                return true;
            }
            TokenTree::Group(group) if tokens_contain_cfg_ident(group.stream()) => return true,
            _ => {}
        }
    }
    false
}

fn meta_has_cfg(meta: &syn::Meta) -> bool {
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if matches!(seg_refs.as_slice(), ["cfg"] | ["core" | "std", "cfg"]) {
        return true;
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let syn::Meta::List(list) = meta
    {
        let mut iter = list.tokens.clone().into_iter();
        for tt in &mut iter {
            if matches!(tt, TokenTree::Punct(ref p) if p.as_char() == ',') {
                break;
            }
        }
        let rest: TokenStream = iter.collect();
        let parser = syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated;
        return match syn::parse::Parser::parse2(parser, rest.clone()) {
            Ok(nested) => nested.iter().any(meta_has_cfg),
            Err(_) => tokens_contain_cfg_ident(rest),
        };
    }
    false
}

fn attrs_have_cfg(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| meta_has_cfg(&attr.meta))
}

fn impl_has_unconditional_schema_id(item_impl: &syn::ItemImpl) -> bool {
    item_impl.items.iter().any(|item| {
        if let syn::ImplItem::Fn(method) = item {
            unraw_ident(&method.sig.ident) == "schema_id" && !attrs_have_cfg(&method.attrs)
        } else {
            false
        }
    })
}

fn find_matching_angle_close(tokens: &[TokenTree], open_idx: usize) -> Option<usize> {
    let mut depth: usize = 0;
    let mut prev_dash = false;
    for (offset, tt) in tokens[open_idx..].iter().enumerate() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '<' => {
                depth += 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                if !prev_dash {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(open_idx + offset);
                    }
                }
                prev_dash = false;
            }
            TokenTree::Punct(p) => prev_dash = p.as_char() == '-',
            _ => prev_dash = false,
        }
    }
    None
}

fn token_generics_have_type_or_const(generic_tokens: &[TokenTree]) -> bool {
    let mut depth: usize = 0;
    let mut prev_dash = false;
    let mut param_start = 0usize;
    for (idx, tt) in generic_tokens.iter().enumerate() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '<' => {
                depth += 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                if !prev_dash {
                    depth = depth.saturating_sub(1);
                }
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == ',' && depth == 0 => {
                if let Some(first) = generic_tokens[param_start..idx].first()
                    && !matches!(first, TokenTree::Punct(q) if q.as_char() == '\'')
                {
                    return true;
                }
                param_start = idx + 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) => prev_dash = p.as_char() == '-',
            _ => prev_dash = false,
        }
    }
    generic_tokens[param_start..]
        .first()
        .is_some_and(|first| !matches!(first, TokenTree::Punct(q) if q.as_char() == '\''))
}

fn token_impl_body_has_unconditional_schema_id(body: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = body.into_iter().collect();
    let mut idx = 0;
    let mut pending_cfg = false;

    while idx < tokens.len() {
        match &tokens[idx..] {
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                let attr_cfg = match syn::parse2::<syn::Meta>(group.stream()) {
                    Ok(meta) => meta_has_cfg(&meta),
                    Err(_) => tokens_contain_cfg_ident(group.stream()),
                };
                pending_cfg |= attr_cfg;
                idx += 2;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(_), ..]
                if p.as_char() == '#' && bang.as_char() == '!' =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Ident(kw), TokenTree::Ident(fn_name), ..] if kw == "fn" => {
                if unraw_ident(fn_name) == "schema_id" && !pending_cfg {
                    return true;
                }
                idx += 2;
                continue;
            }
            [TokenTree::Punct(p), ..] if p.as_char() == ';' => {
                pending_cfg = false;
            }
            [TokenTree::Group(g), ..] if g.delimiter() == Delimiter::Brace => {
                pending_cfg = false;
            }
            _ => {}
        }
        idx += 1;
    }
    false
}

fn check_token_impl_missing_schema_id(
    impl_line: usize,
    after_impl: &[TokenTree],
    graph: &JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
    if !matches!(after_impl.first(), Some(TokenTree::Punct(p)) if p.as_char() == '<') {
        return None;
    }
    let close_idx = find_matching_angle_close(after_impl, 0)?;
    if !token_generics_have_type_or_const(&after_impl[1..close_idx]) {
        return None;
    }

    let mut cursor = close_idx + 1;
    let mut leading_colon = false;
    let mut trait_segs = Vec::new();
    if matches!(
        after_impl.get(cursor..cursor + 4),
        Some([
            TokenTree::Punct(dollar),
            TokenTree::Ident(kw),
            TokenTree::Punct(p1),
            TokenTree::Punct(p2),
        ]) if dollar.as_char() == '$'
            && unraw_ident(kw) == "crate"
            && p1.as_char() == ':'
            && p2.as_char() == ':'
    ) {
        trait_segs.push("crate".to_owned());
        cursor += 4;
    } else if matches!(
        after_impl.get(cursor..cursor + 2),
        Some([TokenTree::Punct(p1), TokenTree::Punct(p2)])
            if p1.as_char() == ':' && p2.as_char() == ':'
    ) {
        leading_colon = true;
        cursor += 2;
    }
    while cursor < after_impl.len() {
        match &after_impl[cursor] {
            TokenTree::Ident(id) if id == "for" => {
                cursor += 1;
                break;
            }
            TokenTree::Ident(id) => {
                trait_segs.push(unraw_ident(id));
                cursor += 1;
                if matches!(after_impl.get(cursor), Some(TokenTree::Punct(p)) if p.as_char() == '<')
                    && let Some(end) = find_matching_angle_close(after_impl, cursor)
                {
                    cursor = end + 1;
                }
                if matches!(
                    after_impl.get(cursor..cursor + 2),
                    Some([TokenTree::Punct(p1), TokenTree::Punct(p2)])
                        if p1.as_char() == ':' && p2.as_char() == ':'
                ) {
                    cursor += 2;
                }
            }
            TokenTree::Punct(p) if p.as_char() == ';' => return None,
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => return None,
            _ => return None,
        }
    }

    let seg_refs: Vec<&str> = trait_segs.iter().map(String::as_str).collect();
    if seg_refs.is_empty()
        || !path_segments_are_json_schema(leading_colon, &seg_refs, graph, mod_id)
    {
        return None;
    }

    let mut angle_depth: usize = 0;
    let mut prev_dash = false;
    for tt in &after_impl[cursor..] {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '<' => {
                angle_depth += 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                if !prev_dash {
                    angle_depth = angle_depth.saturating_sub(1);
                }
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == ';' && angle_depth == 0 => return None,
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace && angle_depth == 0 => {
                return (!token_impl_body_has_unconditional_schema_id(g.stream()))
                    .then_some(impl_line);
            }
            TokenTree::Punct(p) => prev_dash = p.as_char() == '-',
            _ => prev_dash = false,
        }
    }
    None
}

fn body_forwards_json_schema_impl(
    stream: TokenStream,
    bindings: &BTreeMap<String, BTreeSet<String>>,
) -> bool {
    let mut has_impl_kw = false;
    let mut uses_any_bound_var = false;
    let mut forwards_arbitrary = false;
    scan_json_schema_macro_body(
        stream,
        bindings,
        &mut has_impl_kw,
        &mut uses_any_bound_var,
        &mut forwards_arbitrary,
    );
    forwards_arbitrary || (has_impl_kw && uses_any_bound_var)
}

fn scan_json_schema_macro_body(
    stream: TokenStream,
    bindings: &BTreeMap<String, BTreeSet<String>>,
    has_impl_kw: &mut bool,
    uses_any_bound_var: &mut bool,
    forwards_arbitrary: &mut bool,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [TokenTree::Punct(dollar), TokenTree::Ident(var), ..] if dollar.as_char() == '$' => {
                let var_name = unraw_ident(var);
                if let Some(kinds) = bindings.get(&var_name) {
                    *uses_any_bound_var = true;
                    if kinds.iter().any(|k| {
                        matches!(
                            k.as_str(),
                            "tt" | "item" | "stmt" | "block" | "expr" | "expr_2021"
                        )
                    }) {
                        *forwards_arbitrary = true;
                    }
                }
                i += 2;
                continue;
            }
            [TokenTree::Ident(id), ..] if id == "impl" => {
                *has_impl_kw = true;
            }
            [TokenTree::Group(group), ..] => {
                scan_json_schema_macro_body(
                    group.stream(),
                    bindings,
                    has_impl_kw,
                    uses_any_bound_var,
                    forwards_arbitrary,
                );
            }
            _ => {}
        }
        i += 1;
    }
}

fn macro_rules_forwards_json_schema_impl(stream: TokenStream) -> bool {
    extract_macro_rules_arms(stream).into_iter().any(|(matcher, body)| {
        let mut bindings = BTreeMap::new();
        collect_matcher_metavars(matcher, &mut bindings);
        body_forwards_json_schema_impl(body, &bindings)
    })
}

fn find_missing_schema_id_in_tokens(
    stream: TokenStream,
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
    if let Ok(parsed) = syn::parse2::<syn::File>(stream.clone()) {
        let item_refs: Vec<&syn::Item> = parsed.items.iter().collect();
        return graph.with_item_scope(mod_id, &item_refs, |graph, local_id| {
            find_missing_schema_id_in_items(&parsed.items, graph, local_id)
        });
    }

    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let local_bindings = collect_token_use_bindings(&tokens);
    if local_bindings.is_empty() {
        find_missing_schema_id_in_token_slice(&tokens, graph, mod_id)
    } else {
        graph.with_binding_scope(mod_id, local_bindings, |graph, local_id| {
            find_missing_schema_id_in_token_slice(&tokens, graph, local_id)
        })
    }
}

fn find_missing_schema_id_in_token_slice(
    tokens: &[TokenTree],
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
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
                if let Some(line) = extract_macro_rules_expansion_bodies(rules_group.stream())
                    .into_iter()
                    .find_map(|body| find_missing_schema_id_in_tokens(body, graph, mod_id))
                {
                    return Some(line);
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
            [TokenTree::Ident(id), after @ ..] if id == "impl" => {
                if let Some(line) =
                    check_token_impl_missing_schema_id(id.span().start().line, after, graph, mod_id)
                {
                    return Some(line);
                }
            }
            [TokenTree::Group(group), ..] => {
                if let Some(line) = find_missing_schema_id_in_tokens(group.stream(), graph, mod_id)
                {
                    return Some(line);
                }
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

fn find_missing_schema_id_in_macro(
    mac: &syn::Macro,
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
    if is_inert_macro_path(&mac.path) {
        return None;
    }
    if is_macro_rules_path(&mac.path) {
        return extract_macro_rules_expansion_bodies(mac.tokens.clone())
            .into_iter()
            .find_map(|body| find_missing_schema_id_in_tokens(body, graph, mod_id));
    }
    if graph.is_non_forwarding_macro_path(&mac.path) {
        return None;
    }
    find_missing_schema_id_in_tokens(mac.tokens.clone(), graph, mod_id)
}

struct JsonSchemaExprVisitor<'a> {
    graph: &'a mut JsonSchemaScopeGraph,
    mod_id: usize,
    found_line: Option<usize>,
}

impl<'ast> syn::visit::Visit<'ast> for JsonSchemaExprVisitor<'_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.found_line.is_some() {
            return;
        }
        self.found_line = find_missing_schema_id_in_block(block, self.graph, self.mod_id);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.found_line.is_some() {
            return;
        }
        self.found_line = find_missing_schema_id_in_macro(mac, self.graph, self.mod_id);
    }
}

fn find_missing_schema_id_in_expr(
    expr: &syn::Expr,
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
    let mut visitor = JsonSchemaExprVisitor { graph, mod_id, found_line: None };
    syn::visit::visit_expr(&mut visitor, expr);
    visitor.found_line
}

fn find_missing_schema_id_in_impl(
    item_impl: &syn::ItemImpl,
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
    let has_type_or_const_param = item_impl
        .generics
        .params
        .iter()
        .any(|param| matches!(param, syn::GenericParam::Type(_) | syn::GenericParam::Const(_)));
    if has_type_or_const_param
        && let Some((trait_path, _)) = &item_impl.trait_
        && path_is_json_schema(trait_path, graph, mod_id)
        && !impl_has_unconditional_schema_id(item_impl)
    {
        return Some(item_impl.impl_token.span.start().line);
    }
    for impl_item in &item_impl.items {
        match impl_item {
            syn::ImplItem::Fn(method) => {
                if let Some(line) = find_missing_schema_id_in_block(&method.block, graph, mod_id) {
                    return Some(line);
                }
            }
            syn::ImplItem::Const(c) => {
                if let Some(line) = find_missing_schema_id_in_expr(&c.expr, graph, mod_id) {
                    return Some(line);
                }
            }
            syn::ImplItem::Macro(m) => {
                if let Some(line) = find_missing_schema_id_in_macro(&m.mac, graph, mod_id) {
                    return Some(line);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_missing_schema_id_in_items(
    items: &[syn::Item],
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
    for item in items {
        match item {
            syn::Item::Impl(item_impl) => {
                if let Some(line) = find_missing_schema_id_in_impl(item_impl, graph, mod_id) {
                    return Some(line);
                }
            }
            syn::Item::Trait(item_trait) => {
                for trait_item in &item_trait.items {
                    match trait_item {
                        syn::TraitItem::Fn(method) => {
                            if let Some(body) = &method.default
                                && let Some(line) =
                                    find_missing_schema_id_in_block(body, graph, mod_id)
                            {
                                return Some(line);
                            }
                        }
                        syn::TraitItem::Const(c) => {
                            if let Some((_, expr)) = &c.default
                                && let Some(line) =
                                    find_missing_schema_id_in_expr(expr, graph, mod_id)
                            {
                                return Some(line);
                            }
                        }
                        syn::TraitItem::Macro(m) => {
                            if let Some(line) =
                                find_missing_schema_id_in_macro(&m.mac, graph, mod_id)
                            {
                                return Some(line);
                            }
                        }
                        _ => {}
                    }
                }
            }
            syn::Item::Mod(item_mod) => {
                if let Some((_, mod_items)) = &item_mod.content {
                    let name = unraw_ident(&item_mod.ident);
                    let child_mod_id =
                        graph.nodes[mod_id].inline_children.get(&name).copied().unwrap_or(mod_id);
                    if let Some(line) =
                        find_missing_schema_id_in_items(mod_items, graph, child_mod_id)
                    {
                        return Some(line);
                    }
                }
            }
            syn::Item::Fn(item_fn) => {
                if let Some(line) = find_missing_schema_id_in_block(&item_fn.block, graph, mod_id) {
                    return Some(line);
                }
            }
            syn::Item::Const(item_const) => {
                if let Some(line) = find_missing_schema_id_in_expr(&item_const.expr, graph, mod_id)
                {
                    return Some(line);
                }
            }
            syn::Item::Static(item_static) => {
                if let Some(line) = find_missing_schema_id_in_expr(&item_static.expr, graph, mod_id)
                {
                    return Some(line);
                }
            }
            syn::Item::Macro(item_macro) => {
                if let Some(line) = find_missing_schema_id_in_macro(&item_macro.mac, graph, mod_id)
                {
                    return Some(line);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_missing_schema_id_in_stmts(
    stmts: &[syn::Stmt],
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
    for stmt in stmts {
        match stmt {
            syn::Stmt::Item(item) => {
                if let Some(line) =
                    find_missing_schema_id_in_items(std::slice::from_ref(item), graph, mod_id)
                {
                    return Some(line);
                }
            }
            syn::Stmt::Local(local) => {
                if let Some(init) = &local.init {
                    if let Some(line) = find_missing_schema_id_in_expr(&init.expr, graph, mod_id) {
                        return Some(line);
                    }
                    if let Some((_, diverge)) = &init.diverge
                        && let Some(line) = find_missing_schema_id_in_expr(diverge, graph, mod_id)
                    {
                        return Some(line);
                    }
                }
            }
            syn::Stmt::Expr(expr, _) => {
                if let Some(line) = find_missing_schema_id_in_expr(expr, graph, mod_id) {
                    return Some(line);
                }
            }
            syn::Stmt::Macro(stmt_mac) => {
                if let Some(line) = find_missing_schema_id_in_macro(&stmt_mac.mac, graph, mod_id) {
                    return Some(line);
                }
            }
        }
    }
    None
}

fn find_missing_schema_id_in_block(
    block: &syn::Block,
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
) -> Option<usize> {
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
            find_missing_schema_id_in_stmts(&block.stmts, graph, block_id)
        })
    } else {
        find_missing_schema_id_in_stmts(&block.stmts, graph, mod_id)
    }
}

fn load_json_schema_module_files(
    graph: &mut JsonSchemaScopeGraph,
    mod_id: usize,
    items: &[syn::Item],
    path_attr_dir: &Path,
    submod_dir: &Path,
    visited_files: &mut BTreeSet<PathBuf>,
    loaded: &mut Vec<(usize, PathBuf, syn::File)>,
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
            graph.nodes.push(JsonSchemaModuleNode {
                parent: Some(mod_id),
                scope_base: None,
                bindings: Vec::new(),
                scope: JsonSchemaNs::with_root_schemars(),
                exports: JsonSchemaNs::default(),
                inline_children: BTreeMap::new(),
            });
            graph.nodes[mod_id].inline_children.insert(name.clone(), child_id);
            graph.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
            if !matches!(m.vis, syn::Visibility::Inherited) {
                graph.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
            }
            let inner_dir = extract_mod_path_attr(&m.attrs)
                .map_or_else(|| submod_dir.join(&name), |rel| path_attr_dir.join(rel));
            load_json_schema_module_files(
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
            graph.nodes.push(JsonSchemaModuleNode {
                parent: Some(mod_id),
                scope_base: None,
                bindings: Vec::new(),
                scope: JsonSchemaNs::with_root_schemars(),
                exports: JsonSchemaNs::default(),
                inline_children: BTreeMap::new(),
            });
            graph.nodes[mod_id].scope.insert_mod_edge(&name, child_id);
            if !matches!(m.vis, syn::Visibility::Inherited) {
                graph.nodes[mod_id].exports.insert_mod_edge(&name, child_id);
            }
            let (child_path_dir, child_submod_dir) = module_search_dirs(&mod_file, is_path_attr);
            load_json_schema_module_files(
                graph,
                child_id,
                &parsed.items,
                &child_path_dir,
                &child_submod_dir,
                visited_files,
                loaded,
            )?;
            loaded.push((child_id, mod_file, parsed));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn find_generic_json_schema_impl_missing_schema_id(
    source: &str,
) -> Result<Option<usize>, String> {
    let parsed = syn::parse_file(source).map_err(|err| err.to_string())?;
    let mut graph = JsonSchemaScopeGraph::from_items(&parsed.items);
    Ok(find_missing_schema_id_in_items(&parsed.items, &mut graph, 0))
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/json_schema.rs"]
mod proptests;
