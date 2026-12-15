use super::*;

#[test]
fn verin_verus_ratchet_enforces_metadata_and_rejects_stale_allowlist() -> Result<(), String> {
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
    assert_eq!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]), Ok(()));

    // Unverified crate using `#[verin::model]` fails unless allowlisted.
    dir.write(
        "crates/symbiote-debt/Cargo.toml",
        "[package]\nname = \"symbiote-debt\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write("crates/symbiote-debt/src/lib.rs", "#[verin::model]\npub struct M { x: u8 }\n")?;
    assert!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]).is_err());
    assert_eq!(
        check_verin_crates_enable_verus_with_allowlist(&dir.path, &["crates/symbiote-debt"]),
        Ok(())
    );

    // Enabling Verus on an allowlisted crate must fail until the stale entry is removed.
    dir.write(
            "crates/symbiote-debt/Cargo.toml",
            "[package]\nname = \"symbiote-debt\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
        )?;
    assert!(
        check_verin_crates_enable_verus_with_allowlist(&dir.path, &["crates/symbiote-debt"])
            .is_err()
    );
    assert_eq!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]), Ok(()));

    // `xtask` defining `#[verin::...]` types must also enable Verus verification.
    dir.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n")?;
    dir.write("xtask/src/main.rs", "#[verin::closed_set]\nenum Mode { A }\n")?;
    assert!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]).is_err());
    dir.write(
        "xtask/Cargo.toml",
        "[package]\nname = \"xtask\"\nversion = \"0.0.0\"\n\n[package.metadata.verus]\nverify = true\n",
    )?;
    assert_eq!(check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]), Ok(()));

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
            check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]).is_err(),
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
            check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]),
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
    let err = check_verin_crates_enable_verus_with_allowlist(&dir.path, &[]);
    assert!(
        err.as_ref().is_err_and(|msg| msg.contains("crates/symbiote-out")),
        "expected out-of-line crate::defs::bounded to require verus metadata, got: {err:?}"
    );
    Ok(())
}
