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
    resolve_out_of_line_mod_file, unraw_ident,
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
            let canonical = fs::canonicalize(&entry_file).unwrap_or_else(|_| entry_file.clone());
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
            let root_env = JsonSchemaEnv { graph: &graph, mod_id: 0 };
            if let Some(line) = find_missing_schema_id_in_items(&parsed.items, root_env) {
                return Err(format!(
                    "generic `JsonSchema` impl missing unconditional `fn schema_id` in `{}:{line}`",
                    entry_file.display(),
                ));
            }
            for (child_id, child_path, child_file) in &loaded {
                let child_env = JsonSchemaEnv { graph: &graph, mod_id: *child_id };
                if let Some(line) = find_missing_schema_id_in_items(&child_file.items, child_env) {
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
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

#[derive(Debug, Clone, Default)]
struct JsonSchemaModuleNode {
    parent: Option<usize>,
    bindings: Vec<SynUseBinding>,
    scope: JsonSchemaNs,
    exports: JsonSchemaNs,
    inline_children: BTreeMap<String, usize>,
}

#[derive(Debug, Clone)]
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
                bindings: Vec::new(),
                scope: JsonSchemaNs::with_root_schemars(),
                exports: JsonSchemaNs::default(),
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
        let forwards = macro_rules_forwards_json_schema_impl(body);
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
                self.nodes.push(JsonSchemaModuleNode {
                    parent: Some(mod_id),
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
                self.register_module_items(child_id, &child_refs);
            }
        }
    }

    fn fork_with_items(&self, enclosing: usize, items: &[&syn::Item]) -> (Self, usize) {
        let mut forked = self.clone();
        let block_id = forked.nodes.len();
        let parent = forked.nodes[enclosing].parent;
        let scope = forked.nodes[enclosing].scope.clone();
        forked.nodes.push(JsonSchemaModuleNode {
            parent,
            bindings: Vec::new(),
            scope,
            exports: JsonSchemaNs::default(),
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
        forked.nodes.push(JsonSchemaModuleNode {
            parent,
            bindings,
            scope,
            exports: JsonSchemaNs::default(),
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

    fn view_ns(&self, viewer: usize, target: usize) -> &JsonSchemaNs {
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

    fn eval_binding(&self, mod_id: usize, binding: &SynUseBinding) -> JsonSchemaNs {
        let mut delta = JsonSchemaNs::default();
        let segs: Vec<&str> = binding.path.iter().map(String::as_str).collect();
        let local_name = binding.local_name.as_deref();
        if !binding.leading_colon {
            if let ["crate", rest @ ..] = segs.as_slice() {
                self.eval_from_nodes(mod_id, BTreeSet::from([0]), rest, local_name, &mut delta);
                if matches!(rest, [.., "JsonSchema"])
                    && let Some(alias) = local_name
                {
                    delta.traits.insert(alias.to_owned());
                }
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
                if matches!(rest, [.., "JsonSchema"])
                    && let Some(alias) = local_name
                {
                    delta.traits.insert(alias.to_owned());
                }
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
                if matches!(&segs[super_count..], [.., "JsonSchema"])
                    && let Some(alias) = local_name
                {
                    delta.traits.insert(alias.to_owned());
                }
                return delta;
            }
            if let [head, rest @ ..] = segs.as_slice()
                && let Some(targets) = self.nodes[mod_id].scope.mod_edges.get(*head)
            {
                self.eval_from_nodes(mod_id, targets.clone(), rest, local_name, &mut delta);
                if matches!(rest, [.., "JsonSchema"])
                    && let Some(alias) = local_name
                {
                    delta.traits.insert(alias.to_owned());
                }
                return delta;
            }
        }
        eval_direct_json_schema_binding(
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
                            delta.merge_from(self.view_ns(viewer, id));
                        }
                    }
                    return;
                }
                [name] => {
                    for &id in &frontier {
                        let source = self.view_ns(viewer, id);
                        if source.crates.contains(*name)
                            && let Some(alias) = local_name
                        {
                            delta.crates.insert(alias.to_owned());
                        }
                        if source.traits.contains(*name)
                            && let Some(alias) = local_name
                        {
                            delta.traits.insert(alias.to_owned());
                        }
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
                        if let [root, "JsonSchema"] = rest
                            && source.crates.contains(*root)
                            && let Some(alias) = local_name
                        {
                            delta.traits.insert(alias.to_owned());
                        }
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

fn eval_direct_json_schema_binding(
    lookup: &JsonSchemaNs,
    leading_colon: bool,
    segs: &[&str],
    local_name: Option<&str>,
    delta: &mut JsonSchemaNs,
) {
    let is_schemars_root = |root: &str| {
        if leading_colon { root == "schemars" } else { lookup.crates.contains(root) }
    };
    match segs {
        [root] if is_schemars_root(root) => {
            if let Some(alias) = local_name {
                delta.crates.insert(alias.to_owned());
            }
        }
        [root, "JsonSchema"] if is_schemars_root(root) => {
            if let Some(alias) = local_name {
                delta.traits.insert(alias.to_owned());
            }
        }
        [.., "JsonSchema"] => {
            if let Some(alias) = local_name {
                delta.traits.insert(alias.to_owned());
            }
        }
        [item] if !leading_colon && lookup.traits.contains(*item) => {
            if let Some(alias) = local_name {
                delta.traits.insert(alias.to_owned());
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
struct JsonSchemaEnv<'a> {
    graph: &'a JsonSchemaScopeGraph,
    mod_id: usize,
}

impl JsonSchemaEnv<'_> {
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

fn path_segments_are_json_schema(
    leading_colon: bool,
    segs: &[&str],
    env: JsonSchemaEnv<'_>,
) -> bool {
    if segs.last().copied() == Some("JsonSchema") {
        return true;
    }
    if !leading_colon {
        if let [single] = segs {
            return env.graph.nodes[env.mod_id].scope.traits.contains(*single);
        }
        if let Some((base_id, rel_segs)) = env.resolve_relative_root(segs) {
            let mut frontier = BTreeSet::from([base_id]);
            for split in 0..rel_segs.len() {
                let tail = &rel_segs[split..];
                if let [leaf] = tail
                    && frontier
                        .iter()
                        .any(|&id| env.graph.view_ns(env.mod_id, id).traits.contains(*leaf))
                {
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
    }
    false
}

fn path_is_json_schema(path: &syn::Path, env: JsonSchemaEnv<'_>) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    path_segments_are_json_schema(path.leading_colon.is_some(), &seg_refs, env)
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
    env: JsonSchemaEnv<'_>,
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
    if seg_refs.is_empty() || !path_segments_are_json_schema(leading_colon, &seg_refs, env) {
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
    enclosing: JsonSchemaEnv<'_>,
) -> Option<usize> {
    if let Ok(parsed) = syn::parse2::<syn::File>(stream.clone()) {
        let item_refs: Vec<&syn::Item> = parsed.items.iter().collect();
        let (forked, local_id) = enclosing.graph.fork_with_items(enclosing.mod_id, &item_refs);
        let env = JsonSchemaEnv { graph: &forked, mod_id: local_id };
        return find_missing_schema_id_in_items(&parsed.items, env);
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
        JsonSchemaEnv { graph: &forked_storage, mod_id: local_id }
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
                if let Some(line) = extract_macro_rules_expansion_bodies(rules_group.stream())
                    .into_iter()
                    .find_map(|body| find_missing_schema_id_in_tokens(body, env))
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
                            && env.graph.is_non_forwarding_macro_name(&unraw_ident(id)))) =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Ident(id), after @ ..] if id == "impl" => {
                if let Some(line) =
                    check_token_impl_missing_schema_id(id.span().start().line, after, env)
                {
                    return Some(line);
                }
            }
            [TokenTree::Group(group), ..] => {
                if let Some(line) = find_missing_schema_id_in_tokens(group.stream(), env) {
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
    enclosing: JsonSchemaEnv<'_>,
) -> Option<usize> {
    if is_inert_macro_path(&mac.path) {
        return None;
    }
    if is_macro_rules_path(&mac.path) {
        return extract_macro_rules_expansion_bodies(mac.tokens.clone())
            .into_iter()
            .find_map(|body| find_missing_schema_id_in_tokens(body, enclosing));
    }
    if enclosing.graph.is_non_forwarding_macro_path(&mac.path) {
        return None;
    }
    find_missing_schema_id_in_tokens(mac.tokens.clone(), enclosing)
}

struct JsonSchemaExprVisitor<'a> {
    env: JsonSchemaEnv<'a>,
    found_line: Option<usize>,
}

impl<'ast> syn::visit::Visit<'ast> for JsonSchemaExprVisitor<'_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.found_line.is_some() {
            return;
        }
        self.found_line = find_missing_schema_id_in_block(block, self.env);
    }

    fn visit_item(&mut self, item: &'ast syn::Item) {
        if self.found_line.is_some() {
            return;
        }
        self.found_line = find_missing_schema_id_in_items(std::slice::from_ref(item), self.env);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.found_line.is_some() {
            return;
        }
        self.found_line = find_missing_schema_id_in_macro(mac, self.env);
    }
}

fn find_missing_schema_id_in_expr(expr: &syn::Expr, env: JsonSchemaEnv<'_>) -> Option<usize> {
    let mut visitor = JsonSchemaExprVisitor { env, found_line: None };
    syn::visit::visit_expr(&mut visitor, expr);
    visitor.found_line
}

fn find_missing_schema_id_in_items(items: &[syn::Item], env: JsonSchemaEnv<'_>) -> Option<usize> {
    for item in items {
        match item {
            syn::Item::Impl(item_impl) => {
                let has_type_or_const_param = item_impl.generics.params.iter().any(|param| {
                    matches!(param, syn::GenericParam::Type(_) | syn::GenericParam::Const(_))
                });
                if has_type_or_const_param
                    && let Some((trait_path, _)) = &item_impl.trait_
                    && path_is_json_schema(trait_path, env)
                    && !impl_has_unconditional_schema_id(item_impl)
                {
                    return Some(item_impl.impl_token.span.start().line);
                }
                for impl_item in &item_impl.items {
                    match impl_item {
                        syn::ImplItem::Fn(method) => {
                            if let Some(line) = find_missing_schema_id_in_block(&method.block, env)
                            {
                                return Some(line);
                            }
                        }
                        syn::ImplItem::Const(c) => {
                            if let Some(line) = find_missing_schema_id_in_expr(&c.expr, env) {
                                return Some(line);
                            }
                        }
                        syn::ImplItem::Macro(m) => {
                            if let Some(line) = find_missing_schema_id_in_macro(&m.mac, env) {
                                return Some(line);
                            }
                        }
                        _ => {}
                    }
                }
            }
            syn::Item::Trait(item_trait) => {
                for trait_item in &item_trait.items {
                    match trait_item {
                        syn::TraitItem::Fn(method) => {
                            if let Some(body) = &method.default
                                && let Some(line) = find_missing_schema_id_in_block(body, env)
                            {
                                return Some(line);
                            }
                        }
                        syn::TraitItem::Const(c) => {
                            if let Some((_, expr)) = &c.default
                                && let Some(line) = find_missing_schema_id_in_expr(expr, env)
                            {
                                return Some(line);
                            }
                        }
                        syn::TraitItem::Macro(m) => {
                            if let Some(line) = find_missing_schema_id_in_macro(&m.mac, env) {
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
                    if let Some(&child_id) = env.graph.nodes[env.mod_id].inline_children.get(&name)
                    {
                        let child_env = JsonSchemaEnv { graph: env.graph, mod_id: child_id };
                        if let Some(line) = find_missing_schema_id_in_items(mod_items, child_env) {
                            return Some(line);
                        }
                    }
                }
            }
            syn::Item::Fn(item_fn) => {
                if let Some(line) = find_missing_schema_id_in_block(&item_fn.block, env) {
                    return Some(line);
                }
            }
            syn::Item::Const(item_const) => {
                if let Some(line) = find_missing_schema_id_in_expr(&item_const.expr, env) {
                    return Some(line);
                }
            }
            syn::Item::Static(item_static) => {
                if let Some(line) = find_missing_schema_id_in_expr(&item_static.expr, env) {
                    return Some(line);
                }
            }
            syn::Item::Macro(item_macro) => {
                if let Some(line) = find_missing_schema_id_in_macro(&item_macro.mac, env) {
                    return Some(line);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_missing_schema_id_in_block(
    block: &syn::Block,
    enclosing: JsonSchemaEnv<'_>,
) -> Option<usize> {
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
        JsonSchemaEnv { graph: &forked_storage, mod_id: block_id }
    } else {
        enclosing
    };
    for stmt in &block.stmts {
        match stmt {
            syn::Stmt::Item(item) => {
                if let Some(line) = find_missing_schema_id_in_items(std::slice::from_ref(item), env)
                {
                    return Some(line);
                }
            }
            syn::Stmt::Local(local) => {
                if let Some(init) = &local.init {
                    if let Some(line) = find_missing_schema_id_in_expr(&init.expr, env) {
                        return Some(line);
                    }
                    if let Some((_, diverge)) = &init.diverge
                        && let Some(line) = find_missing_schema_id_in_expr(diverge, env)
                    {
                        return Some(line);
                    }
                }
            }
            syn::Stmt::Expr(expr, _) => {
                if let Some(line) = find_missing_schema_id_in_expr(expr, env) {
                    return Some(line);
                }
            }
            syn::Stmt::Macro(stmt_mac) => {
                if let Some(line) = find_missing_schema_id_in_macro(&stmt_mac.mac, env) {
                    return Some(line);
                }
            }
        }
    }
    None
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
        graph.record_item_macro_rules(item);
        let syn::Item::Mod(m) = item else {
            continue;
        };
        let name = unraw_ident(&m.ident);
        if let Some((_, mod_items)) = &m.content {
            let child_id = graph.nodes.len();
            graph.nodes.push(JsonSchemaModuleNode {
                parent: Some(mod_id),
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
            let canonical = fs::canonicalize(&mod_file).unwrap_or_else(|_| mod_file.clone());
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
    let graph = JsonSchemaScopeGraph::from_items(&parsed.items);
    let root_env = JsonSchemaEnv { graph: &graph, mod_id: 0 };
    Ok(find_missing_schema_id_in_items(&parsed.items, root_env))
}
