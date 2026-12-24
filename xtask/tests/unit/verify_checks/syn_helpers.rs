use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};

use super::TempDir;
use crate::verify_checks::syn_helpers::{
    SynUseBinding, collect_item_use_bindings, collect_matcher_metavars, collect_token_use_bindings,
    extract_macro_rules_arms, extract_macro_rules_expansion_bodies, extract_mod_path_attr,
    is_inert_macro_path, item_attrs, items_affect_local_scope, module_search_dirs,
    module_search_dirs_for_known_root, resolve_out_of_line_mod_file, rewrite_dollar_crate_tokens,
    visit_item_macro_rules,
};

#[test]
fn use_binding_collectors_cover_self_renames_extern_crates_and_tokens() -> Result<(), String> {
    let file = syn::parse_file(concat!(
        "use self;\n",
        "use self as root_alias;\n",
        "use foo::bar as _;\n",
        "pub use ::foo::{self, baz as qux, *};\n",
        "extern crate plain_crate;\n",
        "extern crate ignored_crate as _;\n",
        "pub extern crate real_crate as alias_crate;\n",
        "fn noop() {}\n",
    ))
    .map_err(|err| format!("parse error: {err}"))?;

    let bindings = collect_item_use_bindings(&file.items);
    assert_eq!(
        bindings,
        vec![
            SynUseBinding {
                leading_colon: true,
                path: vec!["foo".to_owned()],
                local_name: Some("foo".to_owned()),
                is_exported: true,
            },
            SynUseBinding {
                leading_colon: true,
                path: vec!["foo".to_owned(), "baz".to_owned()],
                local_name: Some("qux".to_owned()),
                is_exported: true,
            },
            SynUseBinding {
                leading_colon: true,
                path: vec!["foo".to_owned()],
                local_name: None,
                is_exported: true,
            },
            SynUseBinding {
                leading_colon: true,
                path: vec!["real_crate".to_owned()],
                local_name: Some("alias_crate".to_owned()),
                is_exported: true,
            },
        ]
    );

    let tokens: Vec<TokenTree> = concat!(
        "use $crate::alpha::Beta; ",
        "use 123; ",
        "extern crate alpha as beta; ",
        "extern crate alpha, beta; ",
        "extern crate gamma as _; ",
        "extern crate plain; ",
        "extern crate 123; ",
        "extern \"C\" fn f() {} ",
        "extern fn g() {} ",
        "extern crate unterminated ",
        "use trailing_no_semi",
    )
    .parse::<TokenStream>()
    .map_err(|err| format!("lex error: {err}"))?
    .into_iter()
    .collect();
    let tok_bindings = collect_token_use_bindings(&tokens);
    assert_eq!(
        tok_bindings,
        vec![
            SynUseBinding {
                leading_colon: false,
                path: vec!["crate".to_owned(), "alpha".to_owned(), "Beta".to_owned()],
                local_name: Some("Beta".to_owned()),
                is_exported: false,
            },
            SynUseBinding {
                leading_colon: true,
                path: vec!["alpha".to_owned()],
                local_name: Some("beta".to_owned()),
                is_exported: false,
            },
        ]
    );

    // Non-dollar-crate `$x` passes through untouched while `$crate` is rewritten inside groups.
    let rewritten = rewrite_dollar_crate_tokens(
        "{ $crate::a + $other }"
            .parse::<TokenStream>()
            .map_err(|err| format!("lex error: {err}"))?,
    )
    .to_string();
    assert!(rewritten.contains("crate :: a") && rewritten.contains("$ other"), "got: {rewritten}");

    Ok(())
}

#[test]
fn macro_rules_extractors_and_item_attrs_cover_edge_variants() -> Result<(), String> {
    let arms_stream: TokenStream = concat!(
        "($x:expr) => { $x }; ",
        "($v:tt) => { $v }, ",
        "($y:ident) => { $y } ",
        "($u:tt) !> { $u } ",
        "($z:tt) == { $z } ",
        "($w:tt) = + { $w } extra",
    )
    .parse()
    .map_err(|err| format!("lex error: {err}"))?;
    let arms = extract_macro_rules_arms(arms_stream.clone());
    assert_eq!(arms.len(), 3);
    assert_eq!(extract_macro_rules_expansion_bodies(arms_stream).len(), 3);

    let mut metavars: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let matcher_stream: TokenStream =
        "($a:expr, ($b:ident), +x:y, $c; $d)".parse().map_err(|err| format!("lex error: {err}"))?;
    collect_matcher_metavars(matcher_stream, &mut metavars);
    assert!(metavars.get("a").is_some_and(|k| k.contains("expr")));
    assert!(metavars.get("b").is_some_and(|k| k.contains("ident")));
    assert!(!metavars.contains_key("c"));

    // Visit macro_rules: named, unnamed, inert stringify!, nested inside wrapper!, and non-bang.
    let file = syn::parse_file(concat!(
        "macro_rules! named { () => {}; }\n",
        "macro_rules! { () => {}; }\n",
        "stringify!(macro_rules! inert_rule { () => {}; });\n",
        "wrapper!(\n",
        "    macro_rules! nested_rule { () => {}; }\n",
        "    macro_rules + not_a_bang {}\n",
        "    other! not_macro_rules {}\n",
        "    { macro_rules! deep_rule { () => {}; } }\n",
        ");\n",
        "fn non_macro() {}\n",
    ))
    .map_err(|err| format!("parse error: {err}"))?;
    let mut seen = Vec::new();
    for item in &file.items {
        visit_item_macro_rules(item, &mut |name, _body| seen.push(name.to_owned()));
    }
    assert_eq!(seen, vec!["named", "nested_rule", "deep_rule"]);
    assert!(items_affect_local_scope(&file.items.iter().collect::<Vec<_>>()));

    let inert_path: syn::Path =
        syn::parse_str("core::concat").map_err(|err| format!("parse path: {err}"))?;
    assert!(is_inert_macro_path(&inert_path));

    // Cover ForeignMod, TraitAlias, Union, and Verbatim arms of `item_attrs`.
    let attr_file = syn::parse_file(concat!(
        "#[allow(dead_code)] extern \"C\" {}\n",
        "#[allow(dead_code)] trait Alias = Copy;\n",
        "#[allow(dead_code)] union MyUnion { a: u8 }\n",
    ))
    .map_err(|err| format!("parse error: {err}"))?;
    for item in &attr_file.items {
        assert_eq!(item_attrs(item).len(), 1);
    }
    assert!(item_attrs(&syn::Item::Verbatim(TokenStream::new())).is_empty());

    // Cover non-NameValue and non-LitStr `#[path]` attributes.
    let path_mod: syn::ItemMod = syn::parse_str("#[path(bad)] #[path = 123] mod m;")
        .map_err(|err| format!("parse mod: {err}"))?;
    assert_eq!(extract_mod_path_attr(&path_mod.attrs), None);

    Ok(())
}

#[test]
fn module_search_dirs_and_nested_mod_rs_resolution_cover_all_fallbacks() -> Result<(), String> {
    // Root path `/` has no parent and no file_stem.
    assert_eq!(module_search_dirs(Path::new("/"), false), (PathBuf::from(""), PathBuf::from("")));
    assert_eq!(
        module_search_dirs_for_known_root(Path::new("/"), false),
        (PathBuf::from(""), PathBuf::from(""))
    );
    // `mod.rs` with `is_root_or_path_attr = false` returns `(parent, parent)`.
    assert_eq!(
        module_search_dirs_for_known_root(Path::new("src/foo/mod.rs"), false),
        (PathBuf::from("src/foo"), PathBuf::from("src/foo"))
    );
    assert_eq!(
        module_search_dirs(Path::new("src/foo.rs"), false),
        (PathBuf::from("src"), PathBuf::from("src/foo"))
    );

    // Nested `sub/mod.rs` resolution in `resolve_out_of_line_mod_file`.
    let dir = TempDir::new("syn-helpers-nested-mod")?;
    dir.write("src/sub/mod.rs", "pub fn ok() {}\n")?;
    let item_mod: syn::ItemMod =
        syn::parse_str("mod sub;").map_err(|err| format!("parse mod: {err}"))?;
    let resolved =
        resolve_out_of_line_mod_file(&item_mod, &dir.path.join("src"), &dir.path.join("src"));
    assert_eq!(resolved, Some((dir.path.join("src/sub/mod.rs"), false)));

    Ok(())
}
