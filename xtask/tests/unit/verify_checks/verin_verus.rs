use super::*;

#[test]
fn verin_verus_ratchet_enforces_metadata_with_zero_allowlists() -> Result<(), String> {
    let dir = TempDir::new("verin-verus-ratchet")?;

    // Verified crate using `#[verin::domain]` passes.
    dir.write(
        "crates/symbiote-ok/Cargo.toml",
        "[package]\nname = \"symbiote-ok\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
    )?;
    dir.write("crates/symbiote-ok/src/lib.rs", "#[verin::domain(1..=10)]\npub struct N(u8);\n")?;

    // Plain crate whose only mention is in a doc comment passes.
    dir.write(
        "crates/symbiote-plain/Cargo.toml",
        "[package]\nname = \"symbiote-plain\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write(
        "crates/symbiote-plain/src/lib.rs",
        "/// Mentions #[verin::domain(1..=10)] in docs only.\npub struct Plain;\n",
    )?;
    assert_eq!(check_verin_crates_enable_verus(&dir.path), Ok(()));

    // Unverified crate using `#[verin::model]` fails unconditionally with zero allowlists.
    dir.write(
        "crates/symbiote-debt/Cargo.toml",
        "[package]\nname = \"symbiote-debt\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write("crates/symbiote-debt/src/lib.rs", "#[verin::model]\npub struct M { x: u8 }\n")?;
    assert!(check_verin_crates_enable_verus(&dir.path).is_err());

    // Enabling Verus metadata makes the crate pass.
    dir.write(
        "crates/symbiote-debt/Cargo.toml",
        "[package]\nname = \"symbiote-debt\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert_eq!(check_verin_crates_enable_verus(&dir.path), Ok(()));

    // `xtask` defining `#[verin::...]` types must also enable Verus verification.
    dir.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n")?;
    dir.write("xtask/src/main.rs", "#[verin::closed_set]\nenum Mode { A }\n")?;
    assert!(check_verin_crates_enable_verus(&dir.path).is_err());
    dir.write(
        "xtask/Cargo.toml",
        "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert_eq!(check_verin_crates_enable_verus(&dir.path), Ok(()));

    Ok(())
}

#[test]
fn verin_verus_ratchet_handles_all_seven_ast_and_import_controls() -> Result<(), String> {
    let manifest_without_verus =
        "[package]\nname = \"symbiote-audit-example\"\nversion = \"0.0.0\"\n";

    // 1-4: Real Verin declarations MUST fail when `[package.metadata.verus] verify = true` is absent.
    let detected_cases = [
        ("direct", "#[verin::domain(1..=7)]\npub struct Count(u8);\n"),
        ("qualified", "#[::verin::domain(1..=7)]\npub struct Count(u8);\n"),
        ("import", "use verin::domain;\n#[domain(1..=7)]\npub struct Count(u8);\n"),
        ("alias", "use verin::domain as bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n"),
        ("crate_alias", "use verin as v;\n#[v::domain(1..=7)]\npub struct Count(u8);\n"),
        ("grouped_import", "use ::verin::{self as v, model as m};\n#[m]\npub struct M { x: u8 }\n"),
        ("glob_import", "use verin::*;\n#[closed_set]\npub enum E { A }\n"),
        ("extern_crate_alias", "extern crate verin as v;\n#[v::closed_set]\npub enum E { A }\n"),
        ("cfg_attr", "#[cfg_attr(all(), verin::domain(1..=7))]\npub struct Count(u8);\n"),
        ("prelude_glob", "use verin::prelude::*;\n#[domain(1..=7)]\npub struct Count(u8);\n"),
        ("prelude_qualified", "#[verin::prelude::domain(1..=7)]\npub struct Count(u8);\n"),
        ("prelude_model", "use verin::prelude as vp;\n#[vp::model]\npub struct M { x: u8 }\n"),
        ("raw_ident_attr", "#[verin::r#domain(1..=7)]\npub struct Count(u8);\n"),
        (
            "nested_mod_super_use",
            "use verin::domain as bounded;\nmod inner { use super::bounded; #[bounded(1..=7)] pub struct Count(u8); }\n",
        ),
        (
            "reexported_local_alias",
            "mod exports { pub use verin::domain as bounded; }\nuse exports::bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
        ),
        (
            "reexported_local_qualified_attr",
            "mod exports { pub use verin::domain as bounded; }\n#[exports::bounded(1..=7)]\npub struct Count(u8);\n",
        ),
        (
            "reexported_local_glob",
            "mod exports { pub use verin::domain as bounded; }\nuse exports::*;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
        ),
        (
            "reexported_nested_and_sibling",
            "mod exports { pub mod inner { pub use verin::domain as bounded; } }\nmod consumer { use super::exports::inner::bounded; #[bounded(1..=7)] pub struct Count(u8); }\n",
        ),
    ];

    for (label, src) in detected_cases {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` to be detected as using verin macros"
        );
        let dir = TempDir::new(&format!("verin-ctrl-{label}"))?;
        dir.write("crates/symbiote-audit-example/Cargo.toml", manifest_without_verus)?;
        dir.write("crates/symbiote-audit-example/src/lib.rs", src)?;
        assert!(
            check_verin_crates_enable_verus(&dir.path).is_err(),
            "expected `{label}` without verus metadata to fail ratchet"
        );
    }

    // 5-7 (+ raw strings, line comments, unrelated imports, module-scoped aliases):
    // Inert mentions MUST pass.
    let inert_cases = [
        ("block_comment", "/* #[verin::domain(1..=7)] */\npub struct Plain;\n"),
        (
            "nested_block_comment",
            "/* outer /* #[verin::model] */ #[verin::closed_set] */\npub struct Plain;\n",
        ),
        ("string", "pub const EXAMPLE: &str = \"#[verin::domain(1..=7)]\";\npub struct Plain;\n"),
        (
            "raw_string",
            "pub const RAW: &str = r#\"#[::verin::domain(1..=7)]\"#;\npub struct Plain;\n",
        ),
        ("line_comment", "// #[verin::domain(1..=7)]\npub struct Plain;\n"),
        ("plain", "pub struct Plain;\n"),
        ("unrelated_import", "use other::verin::domain;\n#[domain(1..=7)]\npub struct Plain;\n"),
        ("unimported_bare_attr", "#[domain(1..=7)]\npub struct Plain;\n"),
        (
            "submodule_reexport_does_not_leak_to_root",
            "pub mod exports { pub use verin::domain as test; }\n#[test]\nfn plain_test() {}\n",
        ),
    ];

    for (label, src) in inert_cases {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(false),
            "expected `{label}` to NOT false-positive as using verin macros"
        );
        let dir = TempDir::new(&format!("verin-inert-{label}"))?;
        dir.write("crates/symbiote-audit-example/Cargo.toml", manifest_without_verus)?;
        dir.write("crates/symbiote-audit-example/src/lib.rs", src)?;
        assert_eq!(
            check_verin_crates_enable_verus(&dir.path),
            Ok(()),
            "expected `{label}` without verus metadata to pass ratchet"
        );
    }

    Ok(())
}

#[test]
fn verin_verus_ratchet_walks_const_and_static_initializers() {
    for (label, src) in [
        ("const_anon_block", "const _: () = { #[verin::domain(1..=7)] pub struct Count(u8); };\n"),
        (
            "static_block",
            "static INIT: () = { use verin::model as m; #[m] pub struct M { x: u8 } };\n",
        ),
        (
            "impl_const_block",
            "struct Host;\nimpl Host { const _: () = { #[verin::closed_set] enum E { A } }; }\n",
        ),
        ("let_block_expr", "fn f() { let _ = { #[verin::domain(1..=7)] struct Local(u8); }; }\n"),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` initializer to be detected"
        );
    }
    assert_eq!(
        super::source_uses_verin_macros(
            "const _: () = { const S: &str = \"#[verin::domain(1..=7)]\"; };\n"
        ),
        Ok(false)
    );
}

#[test]
fn verin_verus_ratchet_inspects_macro_rules_and_macro_invocation_bodies() {
    for (label, src) in [
        (
            "macro_rules_domain",
            "macro_rules! mk { ($n:ident) => { #[verin::domain(1..=7)] pub struct $n(u8); }; }\n",
        ),
        (
            "macro_rules_outer_alias",
            "use verin::domain as bounded;\nmacro_rules! mk { ($n:ident) => { #[bounded(1..=7)] pub struct $n(u8); }; }\n",
        ),
        (
            "macro_rules_inner_alias",
            "macro_rules! mk { ($n:ident) => { use verin::model as m; #[m] pub struct $n { x: u8 } }; }\n",
        ),
        (
            "macro_invocation_items",
            "cfg_if! { if #[cfg(all())] { #[verin::closed_set] pub enum E { A } } }\n",
        ),
        (
            "stmt_macro_invocation",
            "fn f() { define_type! { #[verin::domain(1..=7)] struct Local(u8); } }\n",
        ),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` macro body to be detected"
        );
    }

    for (label, inert) in [
        ("stringify_macro", "const S: &str = stringify!(#[verin::domain(1..=7)]);\n"),
        ("println_literal", "fn f() { println!(\"#[verin::domain(1..=7)]\"); }\n"),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(inert),
            Ok(false),
            "expected `{label}` to remain inert"
        );
    }
}

#[test]
fn verin_scope_graph_handles_cyclic_module_aliases_and_deep_reverse_chains() {
    let cyclic_fanout = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
                pub use verin::domain as bounded;
            }
            #[a::x::y::z::bounded(1..=7)]
            pub struct Count(u8);
        ";
    assert_eq!(super::source_uses_verin_macros(cyclic_fanout), Ok(true));

    let cyclic_clean = "
            pub mod a {
                pub use crate::a as x;
                pub use crate::a as y;
                pub use crate::a as z;
            }
            pub struct Plain;
        ";
    assert_eq!(super::source_uses_verin_macros(cyclic_clean), Ok(false));

    let mut deep_chain = String::new();
    for idx in 0..40 {
        let next = idx + 1;
        let _ = std::fmt::Write::write_fmt(
            &mut deep_chain,
            format_args!("mod m{idx} {{ pub use super::m{next}::bounded; }}\n"),
        );
    }
    deep_chain.push_str("mod m40 { pub use verin::domain as bounded; }\n");
    deep_chain.push_str("#[m0::bounded(1..=7)]\npub struct DeepCount(u8);\n");
    assert_eq!(super::source_uses_verin_macros(&deep_chain), Ok(true));
}

#[test]
fn verin_scope_resolves_out_of_line_crate_path_aliases() -> Result<(), String> {
    let single_file = "
            mod defs;
            use crate::defs::verin::domain as bounded;
            #[bounded(1..=7)]
            pub struct Count(u8);
        ";
    assert_eq!(super::source_uses_verin_macros(single_file), Ok(true));

    let single_file_non_verin = "
            mod domain;
            use crate::domain::Count;
            #[derive(Debug)]
            pub struct Plain(Count);
        ";
    assert_eq!(super::source_uses_verin_macros(single_file_non_verin), Ok(false));

    let dir = TempDir::new("verin-out-of-line-mod")?;
    dir.write(
        "crates/symbiote-out/Cargo.toml",
        "[package]\nname = \"symbiote-out\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write("crates/symbiote-out/src/defs.rs", "pub use verin::domain as bounded;\n")?;
    dir.write(
        "crates/symbiote-out/src/consumer.rs",
        "use crate::defs::bounded;\n#[bounded(1..=7)]\npub struct Count(u8);\n",
    )?;
    dir.write("crates/symbiote-out/src/lib.rs", "mod defs;\nmod consumer;\n")?;
    let err = check_verin_crates_enable_verus(&dir.path);
    assert!(
        err.as_ref().is_err_and(|msg| msg.contains("crates/symbiote-out")),
        "expected out-of-line crate::defs::bounded to require verus metadata, got: {err:?}"
    );
    Ok(())
}

#[test]
fn verin_verus_covers_scope_variants_and_reexports() {
    // 1. Parse error in source_uses_verin_macros.
    assert!(super::source_uses_verin_macros("struct Broken(").is_err());

    // 2. Scope resolution: self::, super:: overflow, crate/prelude aliases & globs,
    //    unresolved suffix fallback, direct prelude/attr re-aliases, and ::verin::prelude::domain.
    for (label, src) in [
        ("crate_inner_attr", "#![verin::domain(1..=2)]\npub struct S;\n"),
        (
            "self_import",
            "mod a { pub use verin::domain as d; }\nuse self::a::d;\n#[d(1..=2)] struct S(u8);\n",
        ),
        (
            "self_attr",
            "mod a { pub use verin::domain as d; }\n#[self::a::d(1..=2)] struct S(u8);\n",
        ),
        ("super_attr", "use verin::domain as d;\nmod inner { #[super::d(1..=2)] struct S(u8); }\n"),
        ("crate_verin_fallback_attr", "#[crate::verin::domain(1..=2)] struct S(u8);\n"),
        (
            "leaf_crate_alias",
            "mod a { pub use verin as v; }\nuse a::v as v2;\n#[v2::domain(1..=2)] struct S(u8);\n",
        ),
        (
            "leaf_crate_glob",
            "mod a { pub use verin as v; }\nuse a::v::*;\n#[domain(1..=2)] struct S(u8);\n",
        ),
        (
            "leaf_prelude_alias",
            "mod a { pub use verin::prelude as p; }\nuse a::p as p2;\n#[p2::domain(1..=2)] struct S(u8);\n",
        ),
        (
            "leaf_prelude_glob",
            "mod a { pub use verin::prelude as p; }\nuse a::p::*;\n#[domain(1..=2)] struct S(u8);\n",
        ),
        (
            "multi_crate_prelude_alias",
            "mod a { pub use verin as v; }\nuse a::v::prelude as p;\n#[p::domain(1..=2)] struct S(u8);\n",
        ),
        (
            "multi_crate_prelude_glob",
            "mod a { pub use verin as v; }\nuse a::v::prelude::*;\n#[domain(1..=2)] struct S(u8);\n",
        ),
        (
            "multi_crate_item",
            "mod a { pub use verin as v; }\nuse a::v::domain as d;\n#[d(1..=2)] struct S(u8);\n",
        ),
        (
            "multi_crate_prelude_item",
            "mod a { pub use verin as v; }\nuse a::v::prelude::domain as d;\n#[d(1..=2)] struct S(u8);\n",
        ),
        (
            "multi_prelude_item",
            "mod a { pub use verin::prelude as p; }\nuse a::p::domain as d;\n#[d(1..=2)] struct S(u8);\n",
        ),
        (
            "mod_edge_glob",
            "mod a { pub mod b { pub use verin::domain as d; } }\nuse a::b::*;\n#[d(1..=2)] struct S(u8);\n",
        ),
        (
            "unresolved_verin_alias",
            "mod u;\nuse crate::u::verin as v;\n#[v::domain(1..=2)] struct S(u8);\n",
        ),
        (
            "unresolved_verin_glob",
            "mod u;\nuse crate::u::verin::*;\n#[domain(1..=2)] struct S(u8);\n",
        ),
        (
            "unresolved_verin_prelude_alias",
            "mod u;\nuse crate::u::verin::prelude as p;\n#[p::domain(1..=2)] struct S(u8);\n",
        ),
        (
            "unresolved_verin_prelude_glob",
            "mod u;\nuse crate::u::verin::prelude::*;\n#[domain(1..=2)] struct S(u8);\n",
        ),
        (
            "direct_leading_prelude_item",
            "use ::verin::prelude::domain as d;\n#[d(1..=2)] struct S(u8);\n",
        ),
        (
            "direct_prelude_re_alias",
            "use verin::prelude as p;\nuse p as p2;\n#[p2::domain(1..=2)] struct S(u8);\n",
        ),
        (
            "direct_prelude_glob",
            "use verin::prelude as p;\nuse p::*;\n#[domain(1..=2)] struct S(u8);\n",
        ),
        (
            "direct_prelude_item",
            "use verin::prelude as p;\nuse p::domain as d;\n#[d(1..=2)] struct S(u8);\n",
        ),
        (
            "direct_attr_re_alias",
            "use verin::domain as d;\nuse d as d2;\n#[d2(1..=2)] struct S(u8);\n",
        ),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` to detect verin macro"
        );
    }
}

#[test]
fn verin_verus_covers_items_traits_stmts_and_macro_token_variants() {
    for (label, src) in [
        ("union_item", "#[verin::model] union U { a: u8 }\n"),
        ("type_item", "#[verin::domain(1..=2)] type T = u8;\n"),
        ("const_attr", "#[verin::domain(1..=2)] const C: u8 = 1;\n"),
        ("static_attr", "#[verin::domain(1..=2)] static S: u8 = 1;\n"),
        ("fn_attr", "#[verin::model] fn f() {}\n"),
        ("macro_attr", "#[verin::model] println!();\n"),
        ("mod_attr", "#[verin::model] mod m {}\n"),
        ("impl_attr", "#[verin::model] impl S {}\n"),
        ("impl_fn_attr", "impl S { #[verin::model] fn f() {} }\n"),
        ("impl_fn_body", "impl S { fn f() { #[verin::domain(1..=2)] struct L(u8); } }\n"),
        ("impl_const_attr", "impl S { #[verin::model] const C: u8 = 1; }\n"),
        ("impl_type_attr", "impl S { #[verin::model] type T = u8; }\n"),
        ("impl_macro_attr", "impl S { #[verin::model] m!(); }\n"),
        ("impl_macro_body", "impl S { m!(#[verin::domain(1..=2)] struct L(u8);); }\n"),
        ("trait_attr", "#[verin::model] trait T {}\n"),
        ("trait_fn_attr", "trait T { #[verin::model] fn f(); }\n"),
        ("trait_fn_default", "trait T { fn f() { #[verin::domain(1..=2)] struct L(u8); } }\n"),
        ("trait_const_attr", "trait T { #[verin::model] const C: u8; }\n"),
        (
            "trait_const_default",
            "trait T { const C: () = { #[verin::domain(1..=2)] struct L(u8); }; }\n",
        ),
        ("trait_type_attr", "trait T { #[verin::model] type A; }\n"),
        ("trait_macro_attr", "trait T { #[verin::model] m!(); }\n"),
        ("trait_macro_body", "trait T { m!(#[verin::domain(1..=2)] struct L(u8);); }\n"),
        ("local_attr", "fn f() { #[verin::model] let x = 1; }\n"),
        (
            "local_diverge",
            "fn f(o: Option<u8>) { let Some(_) = o else { #[verin::domain(1..=2)] struct L(u8); return; }; }\n",
        ),
        ("stmt_expr", "fn f() { { #[verin::domain(1..=2)] struct L(u8); } }\n"),
        ("stmt_macro_attr", "fn f() { #[verin::model] println!(); }\n"),
        ("expr_macro", "const C: () = m!(#[verin::domain(1..=2)] ???);\n"),
        (
            "expr_short_circuit_blocks",
            "const C: ((), ()) = ({ #[verin::domain(1..=2)] struct A(u8); }, { #[verin::domain(1..=2)] struct B(u8); });\n",
        ),
        (
            "expr_short_circuit_macros",
            "const C: ((), ()) = (m!(#[verin::domain(1..=2)] ???), m!(#[verin::domain(1..=2)] ???));\n",
        ),
        ("token_inner_attr", "wrap!(#![verin::domain(1..=2)] ???);\n"),
        (
            "macro_fwd_inner_attr",
            "macro_rules! fwd { ($m:meta) => { #![$m] }; }\nfwd!(#[verin::domain(1..=2)] ???);\n",
        ),
        (
            "macro_fwd_outer_attr",
            "macro_rules! fwd { ($m:meta) => { #[$m] struct S; }; }\nfwd!(#[verin::domain(1..=2)] ???);\n",
        ),
        (
            "path_non_fwd_macro_still_scanned",
            "macro_rules! eat { ($x:ident) => { struct $x; }; }\nwrap!(foo::eat!(#[verin::domain(1..=2)] ???) ???);\n",
        ),
        (
            "token_nested_macro_rules_hit",
            "wrap!(macro_rules! inner { () => { #[verin::domain(1..=2)] struct S(u8); }; } ???);\n",
        ),
        (
            "unresolved_prelude_item",
            "mod u;\nuse crate::u::verin::prelude::domain as d;\n#[d(1..=2)] struct S(u8);\n",
        ),
        ("crate_verin_prelude_attr", "#[crate::verin::prelude::domain(1..=2)] struct S(u8);\n"),
        ("tokens_with_local_use_binding", "wrap!(use verin::domain as d; #[d(1..=2)] ???);\n"),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` to detect verin macro"
        );
    }
}

#[test]
fn verin_verus_covers_inert_cases_multifile_and_io_edges() -> Result<(), String> {
    // Inert / false-branch cases: super overflow, non-forwarding macro in tokens,
    //    unparseable cfg_attr, Verbatim impl/trait items, uninitialized let, non-matching paths.
    let inert_misc = concat!(
        "use super::super::something;\n",
        "use verin::not_a_macro;\n",
        "use ::other::verin;\n",
        "#[super::super::unknown]\n",
        "#[cfg_attr(all(), bad = ,)]\n",
        "#[other::unknown]\n",
        "struct Plain;\n",
        "macro_rules! eat { ($x:ident) => { #![allow(all)] struct $x; }; }\n",
        "wrap!(eat!(#[verin::domain(1..=2)] X) macro_rules! inner_ok { () => { struct S; }; } #![allow(all)] stringify!(#[verin::domain(1..=2)]) ???);\n",
        "impl Plain { fn verbatim_item(); const C: u8 = 1; type T = u8; fn f() { let x; let _ = (1, 2); } }\n",
        "trait Tr { default fn verbatim_trait() {} fn no_body(); const C: u8; type A; }\n",
        "mod external_missing;\n",
    );
    assert_eq!(super::source_uses_verin_macros(inert_misc), Ok(false));

    // Crate-level inner attr in lib.rs and visited-file skip when extra.rs is declared via mod.
    let inner_dir = TempDir::new("verin-verus-inner-attr")?;
    inner_dir.write(
        "crates/demo/Cargo.toml",
        "[package]\nname = \"demo\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    inner_dir.write("crates/demo/src/lib.rs", "#![verin::domain(1..=2)]\nmod extra;\n")?;
    inner_dir.write("crates/demo/src/extra.rs", "pub struct Extra;\n")?;
    assert_eq!(check_verin_crates_enable_verus(&inner_dir.path), Ok(()));
    // Unverified crate with inner attr in lib.rs fails, and plain lib.rs passes without verin attrs.
    inner_dir.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
    assert!(check_verin_crates_enable_verus(&inner_dir.path).is_err());
    inner_dir.write("crates/demo/src/lib.rs", "mod extra;\n")?;
    inner_dir.write("crates/demo/src/main.rs", "mod extra;\nfn main() {}\n")?;
    assert_eq!(check_verin_crates_enable_verus(&inner_dir.path), Ok(()));

    Ok(())
}

#[test]
fn verin_verus_covers_multifile_parse_and_permission_errors() -> Result<(), String> {
    // Multi-file crate tests: top-level non-dir under crates/, dir without Cargo.toml,
    //    pub out-of-line mod, inline mod with #[path], duplicate #[path] to same file,
    //    out-of-line file with inner attr `#![verin::domain(1..=2)]`, invalid Cargo.toml,
    //    invalid Rust syntax & invalid UTF-8 in lib.rs and child mod.
    let dir = TempDir::new("verin-verus-multifile")?;
    dir.write("crates/README.md", "ignored\n")?;
    dir.write("crates/no-manifest/src/lib.rs", "#[verin::domain(1..=2)] struct Ignored(u8);\n")?;
    dir.write(
        "crates/demo/Cargo.toml",
        "[package]\nname = \"demo\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    dir.write(
        "crates/demo/src/lib.rs",
        concat!(
            "pub mod child;\n",
            "#[path = \"child.rs\"] mod dup_child;\n",
            "#[path = \"sub\"] mod inline_with_path { mod leaf; }\n",
            "pub mod pub_inline { pub struct P; }\n",
            "mod missing;\n",
        ),
    )?;
    dir.write("crates/demo/src/child.rs", "#![verin::domain(1..=2)]\npub struct C;\n")?;
    dir.write("crates/demo/src/sub/leaf.rs", "pub struct Leaf;\n")?;
    assert_eq!(check_verin_crates_enable_verus(&dir.path), Ok(()));

    // Unverified multifile crate detects verin inner attributes in child modules.
    dir.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
    assert!(check_verin_crates_enable_verus(&dir.path).is_err());

    // Malformed or invalid UTF-8 Cargo.toml takes precedence even when src has broken Rust.
    dir.write("crates/demo/src/child.rs", "struct Broken(")?;
    dir.write("crates/demo/Cargo.toml", "bad = = =")?;
    let parse_manifest_err = check_verin_crates_enable_verus(&dir.path);
    assert!(
        parse_manifest_err
            .as_ref()
            .is_err_and(|m| m.contains("failed to parse ") && m.contains("Cargo.toml")),
        "expected Cargo.toml parse error before src scan, got: {parse_manifest_err:?}"
    );
    dir.write_bytes("crates/demo/Cargo.toml", &[0xff])?;
    let read_manifest_err = check_verin_crates_enable_verus(&dir.path);
    assert!(
        read_manifest_err
            .as_ref()
            .is_err_and(|m| m.contains("failed to read ") && m.contains("Cargo.toml")),
        "expected Cargo.toml read error before src scan, got: {read_manifest_err:?}"
    );

    // Valid verify = false manifest reports exact child.rs and lib.rs syntax and UTF-8 errors.
    dir.write(
        "crates/demo/Cargo.toml",
        "[package]\nname = \"demo\"\n[package.metadata.verus]\nverify = false\n",
    )?;
    let child_syn_err = check_verin_crates_enable_verus(&dir.path);
    assert!(
        child_syn_err
            .as_ref()
            .is_err_and(|m| m.contains("failed to parse ") && m.contains("child.rs")),
        "expected child.rs parse error, got: {child_syn_err:?}"
    );
    dir.write_bytes("crates/demo/src/child.rs", &[0xff])?;
    let child_utf8_err = check_verin_crates_enable_verus(&dir.path);
    assert!(
        child_utf8_err
            .as_ref()
            .is_err_and(|m| m.contains("failed to read ") && m.contains("child.rs")),
        "expected child.rs read error, got: {child_utf8_err:?}"
    );

    dir.write("crates/demo/src/lib.rs", "struct Broken(")?;
    let lib_syn_err = check_verin_crates_enable_verus(&dir.path);
    assert!(
        lib_syn_err.as_ref().is_err_and(|m| m.contains("failed to parse ") && m.contains("lib.rs")),
        "expected lib.rs parse error, got: {lib_syn_err:?}"
    );
    dir.write_bytes("crates/demo/src/lib.rs", &[0xff])?;
    let lib_utf8_err = check_verin_crates_enable_verus(&dir.path);
    assert!(
        lib_utf8_err.as_ref().is_err_and(|m| m.contains("failed to read ") && m.contains("lib.rs")),
        "expected lib.rs read error, got: {lib_utf8_err:?}"
    );

    // Valid verify = true on the same broken src skips AST scanning by design.
    dir.write(
        "crates/demo/Cargo.toml",
        "[package]\nname = \"demo\"\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert_eq!(check_verin_crates_enable_verus(&dir.path), Ok(()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Unreadable crates/ dir hits fs::read_dir error.
        let locked_crates = TempDir::new("verin-verus-locked-crates")?;
        let cdir = locked_crates.path.join("crates");
        fs::create_dir_all(&cdir).map_err(|e| e.to_string())?;
        fs::set_permissions(&cdir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let res = check_verin_crates_enable_verus(&locked_crates.path);
        fs::set_permissions(&cdir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res.is_err());

        // Unreadable src/ subdir hits collect_files error.
        let locked_src = TempDir::new("verin-verus-locked-src")?;
        locked_src.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
        let sdir = locked_src.path.join("crates/demo/src/locked");
        fs::create_dir_all(&sdir).map_err(|e| e.to_string())?;
        fs::set_permissions(&sdir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let res = check_verin_crates_enable_verus(&locked_src.path);
        fs::set_permissions(&sdir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}

#[test]
fn verin_verus_rejects_unverified_apps_package() -> Result<(), String> {
    // Unverified apps/ package defining a verin attribute fails with exact diagnostic prefix.
    let unverified_app = TempDir::new("verin-verus-unverified-app")?;
    unverified_app.write("apps/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
    unverified_app
        .write("apps/demo/src/main.rs", "#[verin::domain(1..=2)] struct AppBad(u8);\n")?;
    let app_err = check_verin_crates_enable_verus(&unverified_app.path);
    assert!(
        app_err.as_ref().is_err_and(|m| {
            m.starts_with("`apps/demo` defines ")
                && m.contains("[package.metadata.verus] verify = true")
        }),
        "expected exact apps/demo diagnostic, got: {app_err:?}"
    );
    Ok(())
}

#[test]
fn verin_verus_covers_globs_nested_load_errors_and_token_edge_cases() -> Result<(), String> {
    // xtask/ directory without Cargo.toml is ignored cleanly.
    let xtask_no_manifest = TempDir::new("verin-verus-xtask-no-manifest")?;
    fs::create_dir_all(xtask_no_manifest.path.join("xtask")).map_err(|e| e.to_string())?;
    assert_eq!(check_verin_crates_enable_verus(&xtask_no_manifest.path), Ok(()));

    // Recursive module load errors from inline mod and nested out-of-line mod.
    let nested_err = TempDir::new("verin-verus-nested-err")?;
    nested_err.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
    nested_err.write("crates/demo/src/lib.rs", "mod inline_bad { mod bad_leaf; }\n")?;
    nested_err.write("crates/demo/src/inline_bad/bad_leaf.rs", "struct Broken(")?;
    assert!(check_verin_crates_enable_verus(&nested_err.path).is_err());

    let deep_err = TempDir::new("verin-verus-deep-err")?;
    deep_err.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
    deep_err.write("crates/demo/src/lib.rs", "mod outer;\n")?;
    deep_err.write("crates/demo/src/outer.rs", "mod inner;\n")?;
    deep_err.write("crates/demo/src/outer/inner.rs", "struct Broken(")?;
    assert!(check_verin_crates_enable_verus(&deep_err.path).is_err());

    // Branch coverage for glob imports, non-verin macro names, leading-colon attrs,
    // malformed `#`/`#!` token groups, scoped non-forwarding macros, and token-level `use`.
    for (label, src) in [
        (
            "token_stream_with_local_use_binding",
            "wrap!(use verin::domain; #[domain(1..=2)] let x = 1; ???);\n",
        ),
        ("macro_file_inner_verin_attr", "wrap!(#![verin::domain(1..=2)] struct S(u8););\n"),
        (
            "macro_inline_mod_verin_attr",
            "wrap!(mod m { #[verin::domain(1..=2)] struct S(u8); });\n",
        ),
        ("leading_colon_prelude_domain", "#[::verin::prelude::domain(1..=2)] struct S(u8);\n"),
        (
            "scoped_non_forwarding_macro_not_skipped",
            "macro_rules! eat { ($x:ident) => { struct $x; }; }\nwrap!(foo::eat!(#[verin::domain(1..=2)] struct S(u8);) ???);\n",
        ),
    ] {
        assert_eq!(
            super::source_uses_verin_macros(src),
            Ok(true),
            "expected `{label}` to detect verin usage"
        );
    }

    let extra_clean = concat!(
        "mod sub {\n",
        "    pub use verin;\n",
        "    pub use verin::prelude as pre;\n",
        "    pub use verin::domain;\n",
        "}\n",
        "use sub::domain::*;\n",
        "use sub::verin::other;\n",
        "use sub::verin::domain::*;\n",
        "use sub::verin::prelude::other as pother;\n",
        "use sub::verin::prelude::domain::*;\n",
        "use sub::pre::other as pre_other;\n",
        "use sub::pre::domain::*;\n",
        "use super::verin::other as so;\n",
        "use super::verin::domain::*;\n",
        "use verin::other as vo;\n",
        "use verin::domain::*;\n",
        "use verin::prelude::other as vpo;\n",
        "use verin::prelude::domain::*;\n",
        "use verin::prelude as p;\n",
        "use p::other as po;\n",
        "use p::domain::*;\n",
        "use verin::domain as d;\n",
        "use d::*;\n",
        "use ::other_crate::prelude;\n",
        "use other_crate::prelude::domain;\n",
        "use ::single_leading;\n",
        "use single_other;\n",
        "#[::verin::other]\n",
        "#[::verin::prelude::other]\n",
        "#[::other_crate::domain]\n",
        "#[::single_attr]\n",
        "#[crate::verin::other]\n",
        "#[crate::verin::prelude::other]\n",
        "#[cfg_attr]\n",
        "#[cfg_attr(feature = \"x\", allow(dead_code))]\n",
        "struct Clean;\n",
        "macro_rules! eat { ($x:ident) => { #(x) #+(x) #!(x) #+[x] +![x] struct $x; }; }\n",
        "wrap!(\n",
        "    let a = 1; eat!(#[verin::domain(1..=2)] struct Ignored;)\n",
        "    other_mac!(struct Z;)\n",
        "    ::eat!(struct A;)\n",
        "    foo:+eat!(struct B;)\n",
        "    foo+:eat!(struct C;)\n",
        "    macro_rules + not_a_macro {}\n",
        "    #(not_bracket) #+(not_bang) #!(not_bracket) #+[x] +![x]\n",
        "    ???\n",
        ");\n",
    );
    assert_eq!(super::source_uses_verin_macros(extra_clean), Ok(false));

    Ok(())
}

#[test]
fn verin_scope_overlay_preserves_nested_inheritance_and_sibling_isolation() {
    // Nested blocks inherit outer aliases and mod edges without suffix fallback.
    let nested_inherit = concat!(
        "mod exports { pub use verin::domain as outer_dom; }\n",
        "fn f() {\n",
        "    use exports as e;\n",
        "    {\n",
        "        use e::outer_dom as mid_dom;\n",
        "        {\n",
        "            use std::fmt;\n",
        "            #[mid_dom(1..=4)]\n",
        "            struct Deep(u8);\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(nested_inherit), Ok(true));

    // Violating qualified path inside a nested overlay resolves module alias from enclosing block.
    let nested_qualified = concat!(
        "mod exports { pub use verin::domain as outer_dom; }\n",
        "fn f() {\n",
        "    use exports as e;\n",
        "    {\n",
        "        use std::fmt;\n",
        "        #[e::outer_dom(1..=4)]\n",
        "        struct DeepQual(u8);\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(nested_qualified), Ok(true));

    // Block-local module export via glob reaches an inline child mod via use super::* and hits.
    let block_glob_child_hit = concat!(
        "fn f() {\n",
        "    mod local_exp { pub use verin::domain as local_dom; }\n",
        "    use local_exp::*;\n",
        "    mod inner {\n",
        "        use super::*;\n",
        "        #[local_dom(1..=4)]\n",
        "        struct Caught(u8);\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(block_glob_child_hit), Ok(true));

    // Block-local alias does not leak into a following sibling function.
    let sibling_isolation = concat!(
        "fn first() {\n",
        "    mod local_exp { pub use verin::domain as local_dom; }\n",
        "    use local_exp::*;\n",
        "    mod inner {\n",
        "        use super::*;\n",
        "        struct Clean;\n",
        "    }\n",
        "}\n",
        "fn second() {\n",
        "    #[local_dom(1..=4)]\n",
        "    struct Unrelated(u8);\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(sibling_isolation), Ok(false));

    let nested_mod_hit = concat!(
        "fn f() {\n",
        "    use verin::domain as local_dom;\n",
        "    mod inner {\n",
        "        #[super::local_dom(1..=4)]\n",
        "        struct Caught(u8);\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(nested_mod_hit), Ok(true));

    // Macro body resolves public crate:: exports without exposing private root aliases.
    let macro_private_root_alias =
        concat!("use verin::domain as d;\n", "sample! { #[crate::d(1..=2)] struct S(u8); }\n",);
    assert_eq!(super::source_uses_verin_macros(macro_private_root_alias), Ok(false));
    let macro_public_root_alias =
        concat!("pub use verin::domain as d;\n", "sample! { #[crate::d(1..=2)] struct S(u8); }\n",);
    assert_eq!(super::source_uses_verin_macros(macro_public_root_alias), Ok(true));
}

#[test]
fn verin_scope_overlay_rolls_back_macros() {
    // Block-local non-forwarding macro does not suppress calls in a following sibling block.
    let local_macro_removed = concat!(
        "fn first() {\n",
        "    macro_rules! local_eat { ($x:ident) => { struct $x; }; }\n",
        "    local_eat!(#[verin::domain(1..=2)] struct Ignored(u8););\n",
        "}\n",
        "fn second() {\n",
        "    local_eat!(#[verin::domain(1..=2)] struct Caught(u8););\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(local_macro_removed), Ok(true));

    // Block defining a non-forwarding then forwarding macro does not hide sibling attributes.
    let double_transition_removed = concat!(
        "fn first() {\n",
        "    macro_rules! flip { ($x:ident) => { struct $x; }; }\n",
        "    macro_rules! flip { ($($t:tt)*) => { $($t)* }; }\n",
        "    flip!(struct Clean;);\n",
        "}\n",
        "fn second() {\n",
        "    flip!(#[verin::domain(1..=2)] struct Caught(u8););\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(double_transition_removed), Ok(true));

    // Non-forwarding macro inside a block-local inline mod suppresses locally without leaking.
    let nested_mod_macro_local_only = concat!(
        "fn first() {\n",
        "    mod inner {\n",
        "        macro_rules! inner_eat { ($x:ident) => { struct $x; }; }\n",
        "    }\n",
        "    inner_eat!(#[verin::domain(1..=2)] struct Ignored(u8););\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(nested_mod_macro_local_only), Ok(false));
    let nested_mod_macro_removed = concat!(
        "fn first() {\n",
        "    mod inner {\n",
        "        macro_rules! inner_eat { ($x:ident) => { struct $x; }; }\n",
        "    }\n",
        "    inner_eat!(#[verin::domain(1..=2)] struct Ignored(u8););\n",
        "}\n",
        "fn second() {\n",
        "    inner_eat!(#[verin::domain(1..=2)] struct Caught(u8););\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(nested_mod_macro_removed), Ok(true));

    // Outer non-forwarding macro shadowed by forwarding macro catches inside block and restores.
    let shadowed_macro_caught = concat!(
        "macro_rules! eat { ($x:ident) => { struct $x; }; }\n",
        "fn first() {\n",
        "    macro_rules! eat { ($($t:tt)*) => { $($t)* }; }\n",
        "    eat!(#[verin::domain(1..=2)] struct CaughtInner(u8););\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(shadowed_macro_caught), Ok(true));

    let shadowed_macro_restored = concat!(
        "macro_rules! eat { ($x:ident) => { struct $x; }; }\n",
        "fn first() {\n",
        "    macro_rules! eat { ($($t:tt)*) => { $($t)* }; }\n",
        "    eat!(struct Clean;);\n",
        "}\n",
        "fn second() {\n",
        "    eat!(#[verin::domain(1..=2)] struct StillIgnored(u8););\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(shadowed_macro_restored), Ok(false));

    // Duplicate forwarding macro_rules stays forwarding rather than toggling off.
    let duplicate_forwarding = concat!(
        "macro_rules! fwd_twice { ($($t:tt)*) => { $($t)* }; }\n",
        "macro_rules! fwd_twice { ($($t:tt)*) => { $($t)* }; }\n",
        "fwd_twice!(#[verin::domain(1..=2)] struct CaughtTwice(u8););\n",
    );
    assert_eq!(super::source_uses_verin_macros(duplicate_forwarding), Ok(true));
}

#[test]
fn verin_scope_overlay_handles_parent_and_token_bindings() {
    // Nested item and token overlays inherit non-root parent module resolution for super:: paths.
    let item_parent_super = concat!(
        "mod outer {\n",
        "    use verin::domain as d;\n",
        "    mod m {\n",
        "        fn f() {\n",
        "            use std::fmt;\n",
        "            #[super::d(1..=2)]\n",
        "            struct X(u8);\n",
        "        }\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(item_parent_super), Ok(true));
    let token_parent_super = concat!(
        "mod outer {\n",
        "    use verin::domain as d;\n",
        "    mod m {\n",
        "        wrap!(use std::fmt; #[super::d(1..=2)] struct X(u8); ???);\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(token_parent_super), Ok(true));

    // Token-level local use bindings inherit non-root enclosing function aliases without leaking.
    let token_binding_inherits_fn_scope = concat!(
        "fn f() {\n",
        "    use verin::domain as d;\n",
        "    wrap!(use std::fmt; #[d(1..=2)] struct X(u8); ???);\n",
        "}\n",
    );
    assert_eq!(super::source_uses_verin_macros(token_binding_inherits_fn_scope), Ok(true));
    let token_binding_isolation = concat!(
        "wrap!(use verin::domain as tok_dom; struct Clean; ???);\n",
        "wrap!(#[tok_dom(1..=2)] struct Unrelated(u8); ???);\n",
    );
    assert_eq!(super::source_uses_verin_macros(token_binding_isolation), Ok(false));

    // Inner attribute resolves through a local use in the same macro body.
    let macro_inner_attr_with_use =
        "wrap!(#![local_dom(1..=2)] use verin::domain as local_dom; struct S(u8););\n";
    assert_eq!(super::source_uses_verin_macros(macro_inner_attr_with_use), Ok(true));

    // Duplicate non-forwarding macro, unbound metavars, non-macro_rules bang, and clean aliases.
    let clean_macro_edges = concat!(
        "macro_rules! dup_eat { ($x:ident) => { struct $x; }; }\n",
        "macro_rules! dup_eat { ($x:ident, $y:ident) => { struct $x; }; }\n",
        "macro_rules! unbound_var { ($t:tt) => { $unbound $t }; }\n",
        "wrap!(other ! not_mr {} ???);\n",
        "fn clean_stmt_macro() { 1 + 2; println!(\"ok\"); }\n",
        "use other_mod::other_attr as renamed_other;\n",
        "use single_other as renamed_single;\n",
        "#[renamed_other]\n",
        "#[renamed_single]\n",
        "struct Plain;\n",
    );
    assert_eq!(super::source_uses_verin_macros(clean_macro_edges), Ok(false));
}
