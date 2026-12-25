use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proc_macro2::{TokenStream, TokenTree};
use proptest::prelude::*;

use super::{
    SynUseBinding, collect_item_use_bindings, collect_matcher_metavars, collect_token_use_bindings,
    extract_macro_rules_arms, extract_macro_rules_expansion_bodies, extract_mod_path_attr,
    is_inert_macro_path, is_macro_rules_path, item_attrs, items_affect_local_scope,
    module_search_dirs, module_search_dirs_for_known_root, read_and_parse_rust_file,
    resolve_out_of_line_mod_file, rewrite_dollar_crate_tokens, unraw_ident, visit_item_macro_rules,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, TestCaseError> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-syn-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(TestCaseError::fail(format!("create_dir failed: {err}"))),
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        }
        fs::write(&target, content)
            .map_err(|err| TestCaseError::fail(format!("write failed: {err}")))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn ident_str() -> impl Strategy<Value = String> {
    "[a-z]{3,6}".prop_map(|s| format!("id_{s}"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn use_binding_collectors_flatten_trees_renames_globs_and_tokens(
        root in ident_str(),
        leaf in ident_str(),
        alias in ident_str(),
        is_pub in any::<bool>(),
        leading_colon in any::<bool>(),
    ) {
        let vis = if is_pub { "pub " } else { "" };
        let colon = if leading_colon { "::" } else { "" };
        let src = format!(
            "use self;\n\
            use self as self_alias;\n\
            use {root}::{leaf} as _;\n\
            {vis}use {colon}{root}::{{self, {leaf} as {alias}, *}};\n\
            extern crate plain_ext;\n\
            extern crate drop_ext as _;\n\
            {vis}extern crate {root} as {alias};\n\
            fn noop() {{}}\n"
        );
        let parsed = syn::parse_file(&src).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let bindings = collect_item_use_bindings(&parsed.items);
        let expected = vec![
            SynUseBinding {
                leading_colon,
                path: vec![root.clone()],
                local_name: Some(root.clone()),
                is_exported: is_pub,
            },
            SynUseBinding {
                leading_colon,
                path: vec![root.clone(), leaf.clone()],
                local_name: Some(alias.clone()),
                is_exported: is_pub,
            },
            SynUseBinding {
                leading_colon,
                path: vec![root.clone()],
                local_name: None,
                is_exported: is_pub,
            },
            SynUseBinding {
                leading_colon: true,
                path: vec![root.clone()],
                local_name: Some(alias.clone()),
                is_exported: is_pub,
            },
        ];
        prop_assert_eq!(bindings, expected);
        let refs: Vec<&syn::Item> = parsed.items.iter().collect();
        prop_assert!(items_affect_local_scope(&refs));

        let token_src = format!(
            "use $crate::{root}::{leaf}; \
            use 123; \
            extern crate {root} as {alias}; \
            extern crate {root}, {leaf}; \
            extern crate {root} as _; \
            extern crate plain; \
            extern crate 123; \
            extern \"C\" fn f() {{}} \
            extern fn g() {{}} \
            extern crate unterminated \
            use trailing_no_semi"
        );
        let stream = token_src
            .parse::<TokenStream>()
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let tokens: Vec<TokenTree> = stream.into_iter().collect();
        let tok_bindings = collect_token_use_bindings(&tokens);
        prop_assert_eq!(tok_bindings.len(), 2);
        prop_assert_eq!(tok_bindings[0].path.as_slice(), ["crate", root.as_str(), leaf.as_str()]);
        prop_assert_eq!(tok_bindings[1].local_name.as_deref(), Some(alias.as_str()));

        let rw_src = format!("{{ $crate::{root} + ${alias} }}");
        let rw_stream =
            rw_src.parse::<TokenStream>().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let rendered = rewrite_dollar_crate_tokens(rw_stream).to_string();
        let has_crate = rendered.contains(&format!("crate :: {root}"));
        let keeps_other = rendered.contains(&format!("$ {alias}"));
        prop_assert!(has_crate && keeps_other);

        let raw_ident: syn::Ident = syn::parse_str(&format!("r#{root}"))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(unraw_ident(&raw_ident), root);
    }

    #[test]
    fn macro_rules_extractors_and_item_attrs_preserve_ast_structure(
        rule_name in ident_str(),
        var_a in ident_str(),
        var_b in ident_str(),
    ) {
        let arms_src = format!(
            "(${var_a}:expr) => {{ ${var_a} }}; \
            (${var_b}:tt) => {{ ${var_b} }}, \
            () => {{}} \
            ($u:tt) !> {{ $u }} \
            ($z:tt) == {{ $z }} \
            ($w:tt) = + {{ $w }} extra"
        );
        let arms_stream = arms_src
            .parse::<TokenStream>()
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let arms = extract_macro_rules_arms(arms_stream.clone());
        prop_assert_eq!(arms.len(), 3);
        let bodies = extract_macro_rules_expansion_bodies(arms_stream);
        prop_assert_eq!(bodies.len(), 3);

        let mut metavars: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let matcher_src = format!("(${var_a}:expr, (${var_b}:ident), +x:y, $c; d)");
        let matcher_stream = matcher_src
            .parse::<TokenStream>()
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        collect_matcher_metavars(matcher_stream, &mut metavars);
        let has_a = metavars.get(&var_a).is_some_and(|s| s.contains("expr"));
        let has_b = metavars.get(&var_b).is_some_and(|s| s.contains("ident"));
        prop_assert!(has_a && has_b && !metavars.contains_key("c"));

        let macro_src = format!(
            "macro_rules! {rule_name} {{ () => {{}}; }}\n\
            macro_rules! {{ () => {{}}; }}\n\
            stringify!(macro_rules! inert_rule {{ () => {{}}; }});\n\
            wrapper!(\n\
                macro_rules! nested_{rule_name} {{ () => {{}}; }}\n\
                macro_rules + not_bang {{}}\n\
                other! not_rule {{}}\n\
                {{ macro_rules! deep_{rule_name} {{ () => {{}}; }} }}\n\
            );\n\
            fn plain() {{}}\n"
        );
        let parsed =
            syn::parse_file(&macro_src).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let mut seen = Vec::new();
        for item in &parsed.items {
            visit_item_macro_rules(item, &mut |name, _| seen.push(name.to_owned()));
        }
        prop_assert_eq!(
            seen,
            vec![rule_name.clone(), format!("nested_{rule_name}"), format!("deep_{rule_name}")]
        );
        let last_ref = [&parsed.items[parsed.items.len() - 1]];
        prop_assert!(!items_affect_local_scope(&last_ref));

        let cp: syn::Path =
            syn::parse_str("core::concat").map_err(|e| TestCaseError::fail(e.to_string()))?;
        let mp: syn::Path =
            syn::parse_str("macro_rules").map_err(|e| TestCaseError::fail(e.to_string()))?;
        let op: syn::Path =
            syn::parse_str("println").map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(is_inert_macro_path(&cp));
        prop_assert!(!is_inert_macro_path(&op));
        prop_assert!(is_macro_rules_path(&mp));
        prop_assert!(!is_macro_rules_path(&op));

        let all_items_src = concat!(
            "#[a] const C: u8 = 1;\n",
            "#[a] enum E { A }\n",
            "#[a] extern crate core;\n",
            "#[a] fn f() {}\n",
            "#[a] extern \"C\" {}\n",
            "#[a] impl S {}\n",
            "#[a] mac!();\n",
            "#[a] mod m {}\n",
            "#[a] static ST: u8 = 1;\n",
            "#[a] struct S;\n",
            "#[a] trait T {}\n",
            "#[a] trait TA = Copy;\n",
            "#[a] type Ty = u8;\n",
            "#[a] union U { x: u8 }\n",
            "#[a] use core::fmt;\n",
        );
        let all_parsed =
            syn::parse_file(all_items_src).map_err(|e| TestCaseError::fail(e.to_string()))?;
        for item in &all_parsed.items {
            prop_assert_eq!(item_attrs(item).len(), 1);
        }
        prop_assert!(item_attrs(&syn::Item::Verbatim(TokenStream::new())).is_empty());

        let path_mod_bad: syn::ItemMod =
            syn::parse_str("#[other] #[a::path = \"x.rs\"] #[path(bad)] #[path = 123] mod m;")
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(extract_mod_path_attr(&path_mod_bad.attrs), None);

        let path_mod_ok: syn::ItemMod = syn::parse_str(&format!("#[path = \"{rule_name}.rs\"] mod m;"))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            extract_mod_path_attr(&path_mod_ok.attrs),
            Some(format!("{rule_name}.rs"))
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn module_search_dirs_and_file_resolution_match_rust_module_rules(
        stem in ident_str(),
    ) {
        prop_assert_eq!(
            module_search_dirs(Path::new("/"), false),
            (PathBuf::from(""), PathBuf::from(""))
        );
        prop_assert_eq!(
            module_search_dirs_for_known_root(Path::new("/"), false),
            (PathBuf::from(""), PathBuf::from(""))
        );

        let regular = PathBuf::from(format!("src/{stem}.rs"));
        prop_assert_eq!(
            module_search_dirs(&regular, false),
            (PathBuf::from("src"), PathBuf::from(format!("src/{stem}")))
        );
        prop_assert_eq!(
            module_search_dirs(&regular, true),
            (PathBuf::from("src"), PathBuf::from("src"))
        );
        prop_assert_eq!(
            module_search_dirs(Path::new("src/lib.rs"), false),
            (PathBuf::from("src"), PathBuf::from("src"))
        );
        prop_assert_eq!(
            module_search_dirs(Path::new("tests/it.rs"), false),
            (PathBuf::from("tests"), PathBuf::from("tests"))
        );
        prop_assert_eq!(
            module_search_dirs_for_known_root(&regular, false),
            (PathBuf::from("src"), PathBuf::from(format!("src/{stem}")))
        );
        prop_assert_eq!(
            module_search_dirs_for_known_root(&regular, true),
            (PathBuf::from("src"), PathBuf::from("src"))
        );
        prop_assert_eq!(
            module_search_dirs_for_known_root(Path::new("src/sub/mod.rs"), false),
            (PathBuf::from("src/sub"), PathBuf::from("src/sub"))
        );

        let dir = PropTempDir::new("mod-resolve")?;
        let src_dir = dir.path.join("src");
        let m_missing: syn::ItemMod = syn::parse_str(&format!("mod {stem};"))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(resolve_out_of_line_mod_file(&m_missing, &src_dir, &src_dir), None);

        dir.write(&format!("src/{stem}/mod.rs"), "pub fn ok() {}\n")?;
        prop_assert_eq!(
            resolve_out_of_line_mod_file(&m_missing, &src_dir, &src_dir),
            Some((src_dir.join(format!("{stem}/mod.rs")), false))
        );

        dir.write(&format!("src/{stem}.rs"), "pub fn ok() {}\n")?;
        prop_assert_eq!(
            resolve_out_of_line_mod_file(&m_missing, &src_dir, &src_dir),
            Some((src_dir.join(format!("{stem}.rs")), false))
        );

        dir.write("src/custom.rs", "pub fn c() {}\n")?;
        let ok_m: syn::ItemMod = syn::parse_str("#[path = \"custom.rs\"] mod x;")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let miss_m: syn::ItemMod = syn::parse_str("#[path = \"nope.rs\"] mod x;")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            resolve_out_of_line_mod_file(&ok_m, &src_dir, &src_dir),
            Some((src_dir.join("custom.rs"), true))
        );
        prop_assert_eq!(resolve_out_of_line_mod_file(&miss_m, &src_dir, &src_dir), None);

        let ok_parse = read_and_parse_rust_file(&src_dir.join("custom.rs")).is_ok();
        prop_assert!(ok_parse);
        dir.write("src/broken.rs", "fn broken(")?;
        let bad_parse = read_and_parse_rust_file(&src_dir.join("broken.rs")).is_err();
        let miss_parse = read_and_parse_rust_file(&src_dir.join("does_not_exist.rs")).is_err();
        prop_assert!(bad_parse && miss_parse);
    }
}
