//! Shared `syn` AST, `use`-tree, macro-rules, and module-path resolution helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use syn::ext::IdentExt as _;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SynUseBinding {
    pub(super) leading_colon: bool,
    pub(super) path: Vec<String>,
    pub(super) local_name: Option<String>,
    pub(super) is_exported: bool,
}

pub(crate) fn unraw_ident(ident: &syn::Ident) -> String {
    ident.unraw().to_string()
}

fn flatten_syn_use_tree(
    tree: &syn::UseTree,
    leading_colon: bool,
    is_exported: bool,
    prefix: &[String],
    out: &mut Vec<SynUseBinding>,
) {
    match tree {
        syn::UseTree::Path(path_node) => {
            let mut next = prefix.to_vec();
            next.push(unraw_ident(&path_node.ident));
            flatten_syn_use_tree(&path_node.tree, leading_colon, is_exported, &next, out);
        }
        syn::UseTree::Name(name_node) => {
            let seg = unraw_ident(&name_node.ident);
            let mut full = prefix.to_vec();
            if seg != "self" {
                full.push(seg);
            }
            if let Some(last) = full.last().cloned() {
                out.push(SynUseBinding {
                    leading_colon,
                    path: full,
                    local_name: Some(last),
                    is_exported,
                });
            }
        }
        syn::UseTree::Rename(rename_node) => {
            let alias = unraw_ident(&rename_node.rename);
            if alias == "_" {
                return;
            }
            let seg = unraw_ident(&rename_node.ident);
            let mut full = prefix.to_vec();
            if seg != "self" {
                full.push(seg);
            }
            if !full.is_empty() {
                out.push(SynUseBinding {
                    leading_colon,
                    path: full,
                    local_name: Some(alias),
                    is_exported,
                });
            }
        }
        syn::UseTree::Glob(_) => {
            out.push(SynUseBinding {
                leading_colon,
                path: prefix.to_vec(),
                local_name: None,
                is_exported,
            });
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                flatten_syn_use_tree(item, leading_colon, is_exported, prefix, out);
            }
        }
    }
}

pub(super) fn collect_item_use_bindings<'a>(
    items: impl IntoIterator<Item = &'a syn::Item>,
) -> Vec<SynUseBinding> {
    let mut bindings = Vec::new();
    for item in items {
        match item {
            syn::Item::Use(item_use) => {
                let is_exported = !matches!(item_use.vis, syn::Visibility::Inherited);
                flatten_syn_use_tree(
                    &item_use.tree,
                    item_use.leading_colon.is_some(),
                    is_exported,
                    &[],
                    &mut bindings,
                );
            }
            syn::Item::ExternCrate(ext) => {
                let crate_name = unraw_ident(&ext.ident);
                let is_exported = !matches!(ext.vis, syn::Visibility::Inherited);
                if let Some((_, alias_ident)) = &ext.rename {
                    let alias = unraw_ident(alias_ident);
                    if alias != "_" {
                        bindings.push(SynUseBinding {
                            leading_colon: true,
                            path: vec![crate_name],
                            local_name: Some(alias),
                            is_exported,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    bindings
}

pub(super) fn is_inert_macro_path(path: &syn::Path) -> bool {
    path.segments
        .last()
        .is_some_and(|seg| matches!(unraw_ident(&seg.ident).as_str(), "stringify" | "concat"))
}

pub(super) fn is_macro_rules_path(path: &syn::Path) -> bool {
    path.is_ident("macro_rules")
}

pub(super) fn extract_macro_rules_arms(stream: TokenStream) -> Vec<(TokenStream, TokenStream)> {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut arms = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [
                TokenTree::Group(matcher),
                TokenTree::Punct(eq),
                TokenTree::Punct(gt),
                TokenTree::Group(transcriber),
                ..,
            ] if eq.as_char() == '=' && gt.as_char() == '>' => {
                arms.push((matcher.stream(), transcriber.stream()));
                i += 4;
                if matches!(tokens.get(i), Some(TokenTree::Punct(semi)) if semi.as_char() == ';') {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    arms
}

pub(super) fn extract_macro_rules_expansion_bodies(stream: TokenStream) -> Vec<TokenStream> {
    extract_macro_rules_arms(stream).into_iter().map(|(_, body)| body).collect()
}

pub(super) fn collect_matcher_metavars(
    stream: TokenStream,
    bindings: &mut BTreeMap<String, BTreeSet<String>>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i..] {
            [
                TokenTree::Punct(dollar),
                TokenTree::Ident(var),
                TokenTree::Punct(colon),
                TokenTree::Ident(kind),
                ..,
            ] if dollar.as_char() == '$' && colon.as_char() == ':' => {
                bindings.entry(unraw_ident(var)).or_default().insert(unraw_ident(kind));
                i += 4;
                continue;
            }
            [TokenTree::Group(group), ..] => {
                collect_matcher_metavars(group.stream(), bindings);
            }
            _ => {}
        }
        i += 1;
    }
}

pub(super) fn collect_token_use_bindings(tokens: &[TokenTree]) -> Vec<SynUseBinding> {
    let mut bindings = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Ident(id) if id == "use" => {
                if let Some(semi_rel) = tokens[i + 1..]
                    .iter()
                    .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 1 + semi_rel;
                    let stmt_stream: TokenStream = tokens[i..=end].iter().cloned().collect();
                    let normalized = rewrite_dollar_crate_tokens(stmt_stream);
                    if let Ok(item_use) = syn::parse2::<syn::ItemUse>(normalized) {
                        let is_exported = !matches!(item_use.vis, syn::Visibility::Inherited);
                        flatten_syn_use_tree(
                            &item_use.tree,
                            item_use.leading_colon.is_some(),
                            is_exported,
                            &[],
                            &mut bindings,
                        );
                    }
                    i = end + 1;
                    continue;
                }
            }
            TokenTree::Ident(id) if id == "extern" => {
                if let Some(TokenTree::Ident(next)) = tokens.get(i + 1)
                    && next == "crate"
                    && let Some(semi_rel) = tokens[i + 2..]
                        .iter()
                        .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 2 + semi_rel;
                    let stmt_stream: TokenStream = tokens[i..=end].iter().cloned().collect();
                    if let Ok(ext) = syn::parse2::<syn::ItemExternCrate>(stmt_stream)
                        && let Some((_, alias_ident)) = &ext.rename
                    {
                        let alias = unraw_ident(alias_ident);
                        if alias != "_" {
                            bindings.push(SynUseBinding {
                                leading_colon: true,
                                path: vec![unraw_ident(&ext.ident)],
                                local_name: Some(alias),
                                is_exported: !matches!(ext.vis, syn::Visibility::Inherited),
                            });
                        }
                    }
                    i = end + 1;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bindings
}

pub(super) fn rewrite_dollar_crate_tokens(stream: TokenStream) -> TokenStream {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while let Some(tok) = tokens.get(i) {
        if let (TokenTree::Punct(dollar), Some(TokenTree::Ident(kw))) = (tok, tokens.get(i + 1))
            && dollar.as_char() == '$'
            && unraw_ident(kw) == "crate"
        {
            out.push(TokenTree::Ident(kw.clone()));
            i += 2;
            continue;
        }
        if let TokenTree::Group(group) = tok {
            let mut rebuilt = proc_macro2::Group::new(
                group.delimiter(),
                rewrite_dollar_crate_tokens(group.stream()),
            );
            rebuilt.set_span(group.span());
            out.push(TokenTree::Group(rebuilt));
        } else {
            out.push(tok.clone());
        }
        i += 1;
    }
    out.into_iter().collect()
}

pub(super) fn items_affect_local_scope(items: &[&syn::Item]) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            syn::Item::Use(_) | syn::Item::ExternCrate(_) | syn::Item::Mod(_) | syn::Item::Macro(_)
        )
    })
}

pub(super) fn extract_mod_path_attr(attrs: &[syn::Attribute]) -> Option<String> {
    for attr in attrs {
        let segs: Vec<String> =
            attr.meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if segs.len() == 1
            && segs[0] == "path"
            && let syn::Meta::NameValue(nv) = &attr.meta
            && let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(lit), .. }) = &nv.value
        {
            return Some(lit.value());
        }
    }
    None
}

pub(crate) fn module_search_dirs(file: &Path, is_root_or_path_attr: bool) -> (PathBuf, PathBuf) {
    let parent = file.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let file_name = file.file_name().and_then(|name| name.to_str()).unwrap_or("");
    let parent_name = parent.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if is_root_or_path_attr
        || matches!(file_name, "lib.rs" | "main.rs" | "mod.rs" | "build.rs")
        || matches!(parent_name, "tests" | "benches" | "examples" | "bin")
    {
        return (parent.clone(), parent);
    }
    if let Some(stem) = file.file_stem().and_then(|stem| stem.to_str()) {
        return (parent.clone(), parent.join(stem));
    }
    (parent.clone(), parent)
}

pub(super) fn module_search_dirs_for_known_root(
    file: &Path,
    is_root_or_path_attr: bool,
) -> (PathBuf, PathBuf) {
    let parent = file.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let file_name = file.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if is_root_or_path_attr || file_name == "mod.rs" {
        return (parent.clone(), parent);
    }
    if let Some(stem) = file.file_stem().and_then(|stem| stem.to_str()) {
        return (parent.clone(), parent.join(stem));
    }
    (parent.clone(), parent)
}

pub(super) fn resolve_out_of_line_mod_file(
    item_mod: &syn::ItemMod,
    path_attr_dir: &Path,
    submod_dir: &Path,
) -> Option<(PathBuf, bool)> {
    if let Some(rel) = extract_mod_path_attr(&item_mod.attrs) {
        let candidate = path_attr_dir.join(rel);
        return candidate.is_file().then_some((candidate, true));
    }
    let name = unraw_ident(&item_mod.ident);
    let direct = submod_dir.join(format!("{name}.rs"));
    if direct.is_file() {
        return Some((direct, false));
    }
    let nested = submod_dir.join(&name).join("mod.rs");
    if nested.is_file() {
        return Some((nested, false));
    }
    None
}

fn visit_macro_rules_in_tokens(stream: TokenStream, on_rule: &mut impl FnMut(&str, TokenStream)) {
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
                on_rule(&unraw_ident(name), rules_group.stream());
                idx += 4;
                continue;
            }
            [TokenTree::Group(group), ..] => {
                visit_macro_rules_in_tokens(group.stream(), on_rule);
            }
            _ => {}
        }
        idx += 1;
    }
}

pub(super) fn visit_item_macro_rules(
    item: &syn::Item,
    on_rule: &mut impl FnMut(&str, TokenStream),
) {
    if let syn::Item::Macro(m) = item {
        if is_macro_rules_path(&m.mac.path)
            && let Some(ident) = &m.ident
        {
            on_rule(&unraw_ident(ident), m.mac.tokens.clone());
        } else if !is_inert_macro_path(&m.mac.path) {
            visit_macro_rules_in_tokens(m.mac.tokens.clone(), on_rule);
        }
    }
}

pub(super) fn read_and_parse_rust_file(file: &Path) -> Result<syn::File, String> {
    let content = std::fs::read_to_string(file)
        .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
    syn::parse_file(&content).map_err(|err| format!("failed to parse `{}`: {err}", file.display()))
}

pub(super) fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(i) => &i.attrs,
        syn::Item::Enum(i) => &i.attrs,
        syn::Item::ExternCrate(i) => &i.attrs,
        syn::Item::Fn(i) => &i.attrs,
        syn::Item::ForeignMod(i) => &i.attrs,
        syn::Item::Impl(i) => &i.attrs,
        syn::Item::Macro(i) => &i.attrs,
        syn::Item::Mod(i) => &i.attrs,
        syn::Item::Static(i) => &i.attrs,
        syn::Item::Struct(i) => &i.attrs,
        syn::Item::Trait(i) => &i.attrs,
        syn::Item::TraitAlias(i) => &i.attrs,
        syn::Item::Type(i) => &i.attrs,
        syn::Item::Union(i) => &i.attrs,
        syn::Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/syn_helpers.rs"]
mod proptests;
