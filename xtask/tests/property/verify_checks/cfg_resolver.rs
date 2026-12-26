use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proc_macro2::TokenStream;
use proptest::prelude::*;

use super::{
    CfgExpr, Satisfiability, conjoin_attrs_cfg, conjoin_attrs_cfg_strict, eval_static_str_tokens,
    extract_unconditional_mod_path_attrs, has_cfg_test_attr, item_is_cfg_test, parse_cfg_attr_args,
    parse_cfg_expr_tokens, resolve_include_macro_file_strict, resolve_inline_mod_dirs,
    resolve_out_of_line_mod_files_all,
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
            let path = base.join(format!("symbiote-prop-cfg-{label}-{pid}-{id}"));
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

fn eval_truth_table(expr: &CfgExpr, bits: u8) -> bool {
    match expr {
        CfgExpr::True => true,
        CfgExpr::False => false,
        CfgExpr::Atom(name) => {
            let idx: u32 = match name.as_str() {
                "a" => 0,
                "b" => 1,
                _ => 2,
            };
            ((bits >> idx) & 1) == 1
        }
        CfgExpr::Not(inner) => !eval_truth_table(inner, bits),
        CfgExpr::All(items) => items.iter().all(|i| eval_truth_table(i, bits)),
        CfgExpr::Any(items) => items.iter().any(|i| eval_truth_table(i, bits)),
    }
}

fn small_cfg_expr() -> impl Strategy<Value = CfgExpr> {
    let leaf = prop_oneof![
        Just(CfgExpr::True),
        Just(CfgExpr::False),
        Just(CfgExpr::Atom("a".to_owned())),
        Just(CfgExpr::Atom("b".to_owned())),
        Just(CfgExpr::Atom("c".to_owned())),
    ];
    leaf.prop_recursive(3, 16, 3, |inner| {
        prop_oneof![
            inner.clone().prop_map(|e| CfgExpr::Not(Box::new(e))),
            prop::collection::vec(inner.clone(), 0..=3).prop_map(CfgExpr::All),
            prop::collection::vec(inner, 0..=3).prop_map(CfgExpr::Any),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn cfg_expr_algebra_and_dpll_match_exhaustive_truth_table(
        lhs in small_cfg_expr(),
        rhs in small_cfg_expr(),
    ) {
        let conj = CfgExpr::and(lhs.clone(), rhs.clone());
        let disj = CfgExpr::or(lhs.clone(), rhs.clone());
        let neg = lhs.clone().negate();

        let mut conj_sat = false;
        let mut disj_sat = false;
        for bits in 0u8..8 {
            let lv = eval_truth_table(&lhs, bits);
            let rv = eval_truth_table(&rhs, bits);
            prop_assert_eq!(eval_truth_table(&conj, bits), lv && rv);
            prop_assert_eq!(eval_truth_table(&disj, bits), lv || rv);
            prop_assert_eq!(eval_truth_table(&neg, bits), !lv);
            conj_sat |= lv && rv;
            disj_sat |= lv || rv;
        }
        prop_assert_eq!(conj.is_definitely_satisfiable(), conj_sat);
        prop_assert_eq!(conj.is_possibly_satisfiable(), conj_sat);
        prop_assert_eq!(disj.is_definitely_satisfiable(), disj_sat);
        prop_assert_eq!(disj.is_possibly_satisfiable(), disj_sat);

        // Substitution preserves evaluation on remaining assignments.
        let sub_true = conj.substitute("a", true);
        let sub_false = conj.substitute("a", false);
        for bits in 0u8..8 {
            if (bits & 1) == 1 {
                prop_assert_eq!(eval_truth_table(&sub_true, bits), eval_truth_table(&conj, bits));
            } else {
                prop_assert_eq!(eval_truth_table(&sub_false, bits), eval_truth_table(&conj, bits));
            }
        }
    }

    #[test]
    fn cfg_parser_dpll_budget_and_attr_conjoin_preserve_semantics(
        feat in "[a-z]{3,6}",
    ) {
        // Explicit boolean laws and direct True/False helpers.
        let a = CfgExpr::Atom(feat.clone());
        prop_assert_eq!(CfgExpr::and(a.clone(), a.clone().negate()), CfgExpr::False);
        prop_assert_eq!(CfgExpr::or(a.clone(), a.negate()), CfgExpr::True);
        prop_assert_eq!(CfgExpr::True.substitute(&feat, true), CfgExpr::True);
        prop_assert_eq!(CfgExpr::False.substitute(&feat, false), CfgExpr::False);
        prop_assert_eq!(CfgExpr::True.first_atom(), None);
        prop_assert_eq!(CfgExpr::False.first_atom(), None);
        // Nested All/Any flattening + Not(All(...)) unit literal non-atom fallthrough.
        let nested_all = CfgExpr::and(
            CfgExpr::and(CfgExpr::Atom("p".to_owned()), CfgExpr::Atom("q".to_owned())),
            CfgExpr::Atom("r".to_owned()),
        );
        let nested_any = CfgExpr::or(
            CfgExpr::or(CfgExpr::Atom("p".to_owned()), CfgExpr::Atom("q".to_owned())),
            CfgExpr::Atom("r".to_owned()),
        );
        prop_assert!(nested_all.is_definitely_satisfiable());
        prop_assert!(nested_any.is_definitely_satisfiable());
        let not_all = CfgExpr::and(nested_all.negate(), nested_any);
        prop_assert!(not_all.is_definitely_satisfiable());

        // DPLL budget exhaustion: Indeterminate on both branches vs Indeterminate->Sat.
        let hard9 = concat!(
            "all(",
            "any(a0, b0), any(a1, b1), any(a2, b2), any(a3, b3), any(a4, b4), ",
            "any(a5, b5), any(a6, b6), any(a7, b7), any(a8, b8), ",
            "any(c, d), any(c, not(d)), any(not(c), d), any(not(c), not(d))",
            ")"
        );
        let hard9_ts: TokenStream = hard9.parse().map_err(|e| TestCaseError::fail(format!("{e}")))?;
        let hard9_expr = parse_cfg_expr_tokens(hard9_ts)
            .ok_or_else(|| TestCaseError::fail("hard9 should parse"))?;
        prop_assert_eq!(hard9_expr.satisfiability(), Satisfiability::Indeterminate);
        prop_assert!(!hard9_expr.is_definitely_satisfiable());
        prop_assert!(hard9_expr.is_possibly_satisfiable());

        let sat_after_indet = format!("any(not(x), {hard9})");
        let sai_ts: TokenStream =
            sat_after_indet.parse().map_err(|e| TestCaseError::fail(format!("{e}")))?;
        let sai_expr = parse_cfg_expr_tokens(sai_ts)
            .ok_or_else(|| TestCaseError::fail("sat_after_indet should parse"))?;
        prop_assert_eq!(sai_expr.satisfiability(), Satisfiability::Sat);

        // Parse valid cfg forms and reject invalid ones.
        for valid in [
            "true",
            "false",
            "test",
            "r#test",
            "::a",
            "a::b",
            "a::<T>",
            "not(feature = \"a\",)",
            "custom_fn(foo, bar)",
            "key = 123",
            "key = bare",
            "all(key = bare, other)",
            &format!("any(feature = \"{feat}\", not(feature = \"{feat}\"))"),
        ] {
            let ts: TokenStream = valid.parse().map_err(|e| TestCaseError::fail(format!("{e}")))?;
            let ok = parse_cfg_expr_tokens(ts).is_some();
            prop_assert!(ok);
        }
        for invalid in ["123", "all(123)", "any(123)", "not(123)", "not(a, b)", "false, extra"] {
            let ts: TokenStream = invalid.parse().map_err(|e| TestCaseError::fail(format!("{e}")))?;
            prop_assert_eq!(parse_cfg_expr_tokens(ts), None);
        }

        let empty_tail: TokenStream = "all(),".parse().map_err(|e| TestCaseError::fail(format!("{e}")))?;
        let parsed_empty = parse_cfg_attr_args(empty_tail);
        let empty_ok = parsed_empty.is_some_and(|(_, metas)| metas.is_empty());
        prop_assert!(empty_ok);
        for bad_attr in ["123, foo", "all() extra", "all(), 123"] {
            let ts: TokenStream = bad_attr.parse().map_err(|e| TestCaseError::fail(format!("{e}")))?;
            prop_assert!(parse_cfg_attr_args(ts).is_none());
        }

        // Attribute conjunction, strict vs non-strict, and item_is_cfg_test.
        let file = syn::parse_file(&format!(
            "#[cfg(test)] struct T;\n\
            #[core::cfg(feature = \"{feat}\")] #[cfg_attr(all(), cfg(not(feature = \"{feat}\")))] struct Contra;\n\
            #[cfg(123)] #[cfg] #[other] #[cfg_attr(123, foo)] #[cfg_attr(false, cfg(test))] struct Live;\n\
            #[cfg({hard9})] struct Indet;\n"
        ))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(item_is_cfg_test(&file.items[0]));
        prop_assert!(has_cfg_test_attr(super::super::syn_helpers::item_attrs(&file.items[1])));
        prop_assert!(!item_is_cfg_test(&file.items[2]));
        let indet_attrs = super::super::syn_helpers::item_attrs(&file.items[3]);
        prop_assert!(conjoin_attrs_cfg(&CfgExpr::True, indet_attrs).is_some());
        prop_assert!(conjoin_attrs_cfg_strict(&CfgExpr::True, indet_attrs).is_none());
    }

    #[test]
    fn static_str_evaluator_handles_concat_env_and_rejects_dynamic_forms(
        prefix in "[a-z]{2,5}",
        num in 0u32..1000,
    ) {
        let manifest = Path::new("/tmp/pkg");
        let concat_expr = format!("::core::concat!(\"{prefix}\", '_', {num}, 1.5, true, -7, -2.5)");
        let ts: TokenStream = concat_expr.parse().map_err(|e| TestCaseError::fail(format!("{e}")))?;
        prop_assert_eq!(
            eval_static_str_tokens(ts, Some(manifest)),
            Some(format!("{prefix}_{num}1.5true-7-2.5"))
        );

        let fixed_cases: &[(&str, Option<&str>)] = &[
            ("\"hi\",", Some("hi")),
            (
                "::std::concat!(9999999999999999999999999999999999999999, -9999999999999999999999999999999999999999)",
                Some("9999999999999999999999999999999999999999-9999999999999999999999999999999999999999"),
            ),
            ("core::concat!(, \"x\",)", Some("x")),
            ("std::concat!()", Some("")),
            ("env!(\"CARGO_MANIFEST_DIR\", \"missing\")", Some("/tmp/pkg")),
            ("env!(\"OTHER_VAR\")", None),
            ("env!(unknown!())", None),
            ("concat!(b\"bytes\")", None),
            ("concat!(not_a_bool)", None),
            ("concat!(-\"bad\")", None),
            ("concat!(+1)", None),
            ("concat!(-ident)", None),
            ("concat!(unknown!(), \"a\")", None),
            ("concat!(\"a\", unknown!())", None),
            ("unknown!(\"a\")", None),
            ("foo()", None),
            ("foo + ()", None),
            (":foo!()", None),
            ("other::concat!(\"a\")", None),
            ("123", None),
            ("a +", None),
            ("+= x", None),
            (":+ x", None),
            ("core + + x", None),
            ("core : + x", None),
        ];
        for &(expr, expected) in fixed_cases {
            let ts: TokenStream = expr.parse().map_err(|e| TestCaseError::fail(format!("{e}")))?;
            prop_assert_eq!(eval_static_str_tokens(ts, Some(manifest)), expected.map(str::to_owned));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn include_and_mod_path_resolution_merge_branches_and_fail_closed(
        mod_name in "mod_[a-z]{3,6}",
    ) {
        let dir = PropTempDir::new("mod-res")?;
        let src = dir.path.join("src");
        let lib = src.join("lib.rs");

        // resolve_include_macro_file_strict: non-include, existing, missing, dynamic.
        dir.write("src/inc.rs", "pub struct Inc;\n")?;
        let non_inc: syn::Macro =
            syn::parse_str("println!(\"x\")").map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(resolve_include_macro_file_strict(&non_inc, &src, &dir.path, &lib), Ok(None));

        let ok_inc: syn::Macro =
            syn::parse_str("core::include!(\"inc.rs\")").map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            resolve_include_macro_file_strict(&ok_inc, &src, &dir.path, &lib),
            Ok(Some(src.join("inc.rs")))
        );

        let miss_inc: syn::Macro =
            syn::parse_str("include!(\"nope.rs\")").map_err(|e| TestCaseError::fail(e.to_string()))?;
        let miss_err = resolve_include_macro_file_strict(&miss_inc, &src, &dir.path, &lib).is_err();
        prop_assert!(miss_err);

        let dyn_inc: syn::Macro =
            syn::parse_str("include!(other!())").map_err(|e| TestCaseError::fail(e.to_string()))?;
        let dyn_err = resolve_include_macro_file_strict(&dyn_inc, &src, &dir.path, &lib).is_err();
        prop_assert!(dyn_err);

        // extract_unconditional_mod_path_attrs.
        let attrs_mod: syn::ItemMod = syn::parse_str(concat!(
            "#[allow(dead_code)]\n#[path = 123]\n#[path(bad)]\n#[cfg_attr = \"bad\"]\n",
            "#[cfg_attr(123, path = \"ignored.rs\")]\n",
            "#[cfg_attr(all(), path = \"good.rs\")]\nmod m;\n",
        ))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let mut extracted = Vec::new();
        for attr in &attrs_mod.attrs {
            extract_unconditional_mod_path_attrs(&attr.meta, &mut extracted);
        }
        prop_assert_eq!(extracted, vec!["good.rs".to_owned()]);

        // resolve_out_of_line_mod_files_all: False cfg, invalid #[path], duplicate merge,
        // nested mod.rs, direct .rs, complementary cfg_attr, missing default.
        dir.write("src/same.rs", "")?;
        dir.write(&format!("src/{mod_name}/mod.rs"), "")?;
        let bad_mod: syn::ItemMod = syn::parse_str("#[cfg_attr(all(), path = 123)] mod bad;")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            resolve_out_of_line_mod_files_all(&bad_mod, &src, &src, &lib, &CfgExpr::False),
            Ok(Vec::new())
        );
        let bad_out_err =
            resolve_out_of_line_mod_files_all(&bad_mod, &src, &src, &lib, &CfgExpr::True).is_err();
        prop_assert!(bad_out_err);

        let dup_mod: syn::ItemMod = syn::parse_str(&format!(
            "#[allow(dead_code)]\n\
            #[cfg_attr(123, path = \"ignored.rs\")]\n\
            #[cfg_attr(feature = \"a\", path = \"same.rs\")]\n\
            #[cfg_attr(feature = \"b\", path = \"same.rs\")]\n\
            #[cfg_attr(feature = \"c\", path = \"missing.rs\")]\n\
            #[cfg_attr(false, path = \"dead.rs\")]\n\
            #[cfg_attr = \"ignored\"]\n\
            mod {mod_name};\n"
        ))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let out_nested = resolve_out_of_line_mod_files_all(&dup_mod, &src, &src, &lib, &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(out_nested.len(), 2);

        dir.write(&format!("src/{mod_name}.rs"), "")?;
        let out_direct = resolve_out_of_line_mod_files_all(&dup_mod, &src, &src, &lib, &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(out_direct.len(), 2);

        let comp_mod: syn::ItemMod = syn::parse_str(&format!(
            "#[cfg_attr(feature = \"a\", path = \"same.rs\")]\n\
            #[cfg_attr(not(feature = \"a\"), path = \"same.rs\")]\n\
            mod {mod_name};\n"
        ))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let out_comp = resolve_out_of_line_mod_files_all(&comp_mod, &src, &src, &lib, &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(out_comp.len(), 1);

        let missing_default: syn::ItemMod =
            syn::parse_str("mod nonexistent;").map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            resolve_out_of_line_mod_files_all(&missing_default, &src, &src, &lib, &CfgExpr::True),
            Ok(Vec::new())
        );

        // resolve_inline_mod_dirs: invalid #[path], duplicate merge with default_dir,
        // distinct default_dir, unconditional #[path].
        let bad_inline: syn::ItemMod = syn::parse_str("#[path = 123] mod bad {}")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let bad_in_err =
            resolve_inline_mod_dirs(&bad_inline, &src, &src, &lib, &CfgExpr::True).is_err();
        prop_assert!(bad_in_err);

        let dup_inline: syn::ItemMod = syn::parse_str(&format!(
            "#[cfg_attr(feature = \"a\", path = \"{mod_name}\")]\n\
            #[cfg_attr(feature = \"b\", path = \"{mod_name}\")]\n\
            mod {mod_name} {{}}\n"
        ))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let merged = resolve_inline_mod_dirs(&dup_inline, &src, &src, &lib, &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(merged.len(), 1);
        prop_assert!(merged[0].1.is_definitely_satisfiable());

        let distinct_inline: syn::ItemMod = syn::parse_str(&format!(
            "#[cfg_attr(feature = \"a\", path = \"alt\")]\nmod {mod_name} {{}}\n"
        ))
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let distinct = resolve_inline_mod_dirs(&distinct_inline, &src, &src, &lib, &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(distinct.len(), 2);

        let uncond_inline: syn::ItemMod = syn::parse_str("#[path = \"custom\"] mod m {}")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let uncond = resolve_inline_mod_dirs(&uncond_inline, &src, &src, &lib, &CfgExpr::True)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(uncond, vec![(src.join("custom"), CfgExpr::True)]);
    }
}
