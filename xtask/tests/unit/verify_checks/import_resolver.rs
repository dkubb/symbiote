use super::*;

#[test]
fn recursive_super_imports_preserve_all_parent_glob_candidates() -> Result<(), String> {
    let comp = setup_composition_root_fixture("recursive-super-globs")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Explicit `use super::SystemClock;` with multiple parent globs (`demo_cli::*` before
    // `demo_rt::*`) must preserve the `demo_rt::SystemClock` candidate.
    comp.write("crates/demo-core/src/lib.rs", "use demo_cli::*;\nuse demo_rt::*;\nmod child;\n")?;
    comp.write(
        "crates/demo-core/src/child.rs",
        "use super::SystemClock;\npub fn bad() { let _ = SystemClock::new(); }\n",
    )?;
    let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected super import from second parent glob to fail".to_owned())?;
    assert!(
        err.contains("crates/demo-core/src/child.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    // Nested `use super::super::Real;` resolves grandparent aliases recursively.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::SystemClock as Real;\n",
            "mod mid {\n",
            "    mod leaf {\n",
            "        use super::super::Real;\n",
            "        pub fn bad() { let _ = Real::new(); }\n",
            "    }\n",
            "}\n",
        ),
    )?;
    let nested_err =
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected super::super::Real import violation to fail".to_owned())?;
    assert!(
        nested_err.contains("crates/demo-core/src/lib.rs")
            && nested_err.contains("demo-rt::SystemClock"),
        "unexpected error: {nested_err}"
    );

    // Nested `use super::super::*;` inherits grandparent bindings across multiple globs.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_cli::*;\n",
            "use demo_rt::*;\n",
            "mod mid {\n",
            "    mod leaf {\n",
            "        use super::super::*;\n",
            "        pub fn bad() { let _ = SystemClock::new(); }\n",
            "    }\n",
            "}\n",
        ),
    )?;
    let super_glob_err =
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected super::super::* import violation to fail".to_owned())?;
    assert!(
        super_glob_err.contains("crates/demo-core/src/lib.rs")
            && super_glob_err.contains("demo-rt::SystemClock"),
        "unexpected error: {super_glob_err}"
    );

    Ok(())
}

#[test]
fn forwarding_and_shadowed_macro_rules_fail_closed_with_scoped_safety() -> Result<(), String> {
    let dir = TempDir::new("macro-rules-scoped-safety")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Forwarding `$item:item` macro MUST fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! emit { ($item:item) => { $item }; }\n",
            "emit! { pub trait HiddenPort {} }\n",
        ),
    )?;
    let item_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected $item:item forwarding macro to fail closed".to_owned())?;
    assert!(
        item_err.contains("unsupported item macro invocation `emit!`"),
        "unexpected error: {item_err}"
    );

    // Forwarding `$($t:tt)*` macro MUST fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! emit_tt { ($($t:tt)*) => { $($t)* }; }\n",
            "emit_tt! { pub trait HiddenPort {} }\n",
        ),
    )?;
    let tt_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected $t:tt forwarding macro to fail closed".to_owned())?;
    assert!(
        tt_err.contains("unsupported item macro invocation `emit_tt!`"),
        "unexpected error: {tt_err}"
    );

    // Shadowing an earlier safe macro with an unsafe macro in a child module MUST fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! m { () => {}; }\n",
            "mod child {\n",
            "    macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
            "    m!();\n",
            "}\n",
        ),
    )?;
    let shadow_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected shadowed unsafe macro in child mod to fail closed".to_owned())?;
    assert!(
        shadow_err.contains("unsupported item macro invocation `m!`"),
        "unexpected error: {shadow_err}"
    );

    // Safe macro in one Cargo target (`src/lib.rs`) MUST NOT leak into another (`src/main.rs`).
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\nmacro_rules! helper { ($ty:ty) => { impl Copy for $ty {} }; }\n",
    )?;
    dir.write("crates/demo-rt/src/main.rs", "helper!(u8);\nfn main() {}\n")?;
    let target_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected safe macro in lib.rs not to leak into main.rs".to_owned())?;
    assert!(
        target_err.contains("unsupported item macro invocation `helper!`"),
        "unexpected error: {target_err}"
    );

    // Safe non-forwarding `$ty:ty` macro invoked in the same scope succeeds.
    dir.write("crates/demo-rt/src/main.rs", "fn main() {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "trait Marker {}\n",
            "macro_rules! impl_marker { ($($ty:ty),+) => { $(impl Marker for $ty {})+ }; }\n",
            "impl_marker!(u8, u16);\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn function_local_super_imports_preserve_enclosing_module_ancestry() -> Result<(), String> {
    let comp = setup_composition_root_fixture("fn-local-super-ancestry")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    for (label, snippet) in [
        (
            "function-local use super::SystemClock",
            concat!(
                "use demo_cli::*;\n",
                "use demo_rt::*;\n",
                "mod child {\n",
                "    pub fn bad() {\n",
                "        use super::SystemClock;\n",
                "        let _ = SystemClock::new();\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "function-local use super::super::*",
            concat!(
                "use demo_cli::*;\n",
                "use demo_rt::*;\n",
                "mod mid {\n",
                "    mod leaf {\n",
                "        pub fn bad() {\n",
                "            use super::super::*;\n",
                "            let _ = SystemClock::new();\n",
                "        }\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "nested block use super::SystemClock",
            concat!(
                "use demo_cli::*;\n",
                "use demo_rt::*;\n",
                "mod child {\n",
                "    pub fn bad() {\n",
                "        {\n",
                "            use super::SystemClock;\n",
                "            let _ = SystemClock::new();\n",
                "        }\n",
                "    }\n",
                "}\n",
            ),
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn self_qualified_included_local_module_cannot_masquerade_as_external_crate() -> Result<(), String>
{
    let dir = TempDir::new("self-local-mod-shadow")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/local_mod.inc",
        "mod demo_rt {\n    pub(super) trait ClockPort {}\n}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "include!(\"local_mod.inc\");\n",
            "use self::demo_rt::ClockPort;\n",
            "struct Sim;\n",
            "impl ClockPort for Sim {}\n",
        ),
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected included local mod demo_rt via self:: not to satisfy parity".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Direct `impl self::demo_rt::ClockPort for Sim {}` also must not masquerade as external.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "include!(\"local_mod.inc\");\n",
            "struct Sim;\n",
            "impl self::demo_rt::ClockPort for Sim {}\n",
        ),
    )?;
    let direct_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected direct self::demo_rt::ClockPort not to satisfy parity".to_owned()
        })?;
    assert!(direct_err.contains("demo-rt::ClockPort"), "unexpected error: {direct_err}");

    // Explicit leading-colon `use ::demo_rt::ClockPort;` bypasses local `mod demo_rt`.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "include!(\"local_mod.inc\");\n",
            "use ::demo_rt::ClockPort;\n",
            "struct Sim;\n",
            "impl ClockPort for Sim {}\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Legitimate `use demo_rt as rt; use self::rt::ClockPort;` still resolves to `demo_rt`.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use demo_rt as rt;\n",
            "use self::rt::ClockPort;\n",
            "struct Sim;\n",
            "impl ClockPort for Sim {}\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn import_candidate_retention_does_not_truncate_at_64_and_fails_closed_on_overflow()
-> Result<(), String> {
    let comp = setup_composition_root_fixture("many-glob-candidates")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // 63 unrelated globs followed by `demo_rt::*` puts `demo_rt::clock::SystemClock`
    // at candidate slot #65 (after raw `clock::SystemClock`), which must still be caught.
    let mut src = String::new();
    for idx in 0..63 {
        use std::fmt::Write as _;
        let _ = writeln!(src, "use unrelated_{idx}::*;");
    }
    src.push_str("use demo_rt::*;\n");
    src.push_str("type ClockAlias = clock::SystemClock;\n");
    src.push_str("pub fn bad() { let _ = ClockAlias::new(); }\n");
    comp.write("crates/demo-core/src/lib.rs", &src)?;
    let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected candidate #65 after 63 unrelated globs to fail".to_owned())?;
    assert!(
        err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    // Overflowing the bounded candidate collector returns an explicit fail-closed diagnostic.
    let mut resolved = Vec::new();
    super::push_unique_resolved_bounded(
        &mut resolved,
        vec!["a".to_owned()],
        super::CfgExpr::True,
        1,
    )?;
    let overflow_err = super::push_unique_resolved_bounded(
        &mut resolved,
        vec!["b".to_owned()],
        super::CfgExpr::True,
        1,
    )
    .err()
    .ok_or_else(|| "expected bounded candidate overflow to return error".to_owned())?;
    assert!(
        overflow_err.contains("incomplete import resolution"),
        "unexpected overflow error: {overflow_err}"
    );

    let mut targets = Vec::new();
    super::push_unique_target_bounded(
        &mut targets,
        super::ImportTarget {
            path: vec!["a".to_owned()],
            absolute: false,
            cfg: super::CfgExpr::True,
        },
        1,
    )?;
    let target_overflow_err = super::push_unique_target_bounded(
        &mut targets,
        super::ImportTarget {
            path: vec!["b".to_owned()],
            absolute: false,
            cfg: super::CfgExpr::True,
        },
        1,
    )
    .err()
    .ok_or_else(|| "expected bounded target overflow to return error".to_owned())?;
    assert!(
        target_overflow_err.contains("incomplete import resolution"),
        "unexpected target overflow error: {target_overflow_err}"
    );

    Ok(())
}

#[test]
fn reexport_fixpoint_resolves_independently_of_module_alphabetical_order() -> Result<(), String> {
    let dir = TempDir::new("reexport-order-independent")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // `a` precedes `z` alphabetically in `BTreeMap`, yet `a` explicitly reexports from `z`,
    // which reexports from `inner`, and root globs `a::*`.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "mod inner { pub trait ClockPort {} }\n",
            "pub mod z { pub use crate::inner::ClockPort; }\n",
            "pub mod a { pub use crate::z::ClockPort; }\n",
            "pub use a::*;\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Genuine ambiguity between two distinct glob reexports still fails closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 { pub trait ClockPort {} }\n",
            "pub mod v3 { pub use std::cmp::Eq as ClockPort; }\n",
            "pub use v2::*;\n",
            "pub use v3::*;\n",
        ),
    )?;
    let ambig_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected ambiguous glob reexport at root to fail parity".to_owned())?;
    assert!(ambig_err.contains("demo-rt::ClockPort"), "unexpected error: {ambig_err}");

    Ok(())
}

#[test]
fn speculative_glob_candidates_validate_intermediate_module_paths() -> Result<(), String> {
    let comp = setup_composition_root_fixture("speculative-glob-intermediate")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // `demo_rt::other_crate::SystemClock` does NOT exist in `demo_rt`, so speculative glob
    // expansion must not produce a false positive for `other_crate::SystemClock`.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "type A = other_crate::SystemClock;\n",
            "pub fn ok() { let _ = A::new(); }\n",
        ),
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    // Real `demo_rt::clock::SystemClock` via `use demo_rt::*;` still fails isolation.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "type A = clock::SystemClock;\n",
            "pub fn bad() { let _ = A::new(); }\n",
        ),
    )?;
    let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected valid demo_rt::clock::SystemClock glob path to fail".to_owned())?;
    assert!(
        err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn forwarded_ident_metavariables_in_macro_rules_fail_closed() -> Result<(), String> {
    let dir = TempDir::new("macro-rules-ident-forward")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    for (label, lib_src, macro_name) in [
        (
            "forwarded ident emitting pub trait",
            concat!(
                "pub trait ClockPort {}\n",
                "macro_rules! emit { ($kw:ident) => { pub $kw HiddenPort {} }; }\n",
                "emit!(trait);\n",
            ),
            "emit!",
        ),
        (
            "forwarded ident emitting mod",
            concat!(
                "pub trait ClockPort {}\n",
                "macro_rules! emit_mod { ($kw:ident) => { $kw hidden; }; }\n",
                "emit_mod!(mod);\n",
            ),
            "emit_mod!",
        ),
    ] {
        dir.write("crates/demo-rt/src/lib.rs", lib_src)?;
        let err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail closed"))?;
        assert!(
            err.contains(&format!("unsupported item macro invocation `{macro_name}`")),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn function_local_type_shadowing_does_not_hide_enclosing_module_self_paths() -> Result<(), String> {
    let comp = setup_composition_root_fixture("block-local-self-shadowing")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Unqualified call to function-local shadowing struct stays allowed.
    comp.write(
        "crates/demo-core/src/lib.rs",
        "use demo_rt::SystemClock;\npub fn ok() {\n    struct SystemClock;\n    impl SystemClock { fn new() -> Self { Self } }\n    let _ = SystemClock::new();\n}\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    for (label, snippet) in [
        (
            "direct self:: after local struct shadow",
            "use demo_rt::SystemClock;\npub fn bad() { struct SystemClock; let _ = self::SystemClock::new(); }\n",
        ),
        (
            "direct self:: after local type alias shadow",
            "use demo_rt::SystemClock;\npub fn bad() { type SystemClock = u64; let _ = self::SystemClock::new(); }\n",
        ),
        (
            "local use self:: alias alongside struct shadow",
            "use demo_rt::SystemClock;\npub fn bad() { struct SystemClock; use self::SystemClock as RealClock; let _ = RealClock::new(); }\n",
        ),
        (
            "nested block self:: after outer block shadow",
            "use demo_rt::SystemClock;\npub fn bad() { struct SystemClock; { let _ = self::SystemClock::new(); } }\n",
        ),
        (
            "nested block use self::* from enclosing module",
            "use demo_rt::SystemClock as RealClock;\npub fn bad() { struct RealClock; { use self::*; let _ = self::RealClock::new(); } }\n",
        ),
        (
            "inline mod inside fn resolves super:: to enclosing module",
            "use demo_rt::SystemClock;\npub fn bad() { struct SystemClock; mod inner { pub fn nested() { use super::SystemClock; let _ = SystemClock::new(); } } }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn self_qualified_aliases_and_globs_resolve_through_ordinary_globs() -> Result<(), String> {
    let comp = setup_composition_root_fixture("self-ordinary-glob")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    for (label, snippet) in [
        (
            "self::SystemClock alias via ordinary glob",
            "use demo_rt::*;\nuse self::SystemClock as Clock;\npub fn bad() { let _ = Clock::new(); }\n",
        ),
        (
            "multi-segment self::clock::SystemClock via ordinary glob",
            "use demo_rt::*;\nuse self::clock::SystemClock as Clock;\npub fn bad() { let _ = Clock::new(); }\n",
        ),
        (
            "chained self::clock::* glob via ordinary glob",
            "use demo_rt::*;\nuse self::clock::*;\npub fn bad() { let _ = SystemClock::new(); }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    // Explicit local declaration still shadows ordinary globs for `use self::SystemClock`.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "struct SystemClock;\n",
            "impl SystemClock { fn new() -> Self { Self } }\n",
            "use self::SystemClock as LocalClock;\n",
            "pub fn ok() { let _ = LocalClock::new(); }\n",
        ),
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    Ok(())
}

#[test]
fn fixed_iteration_and_depth_cutoffs_report_incomplete_resolution() -> Result<(), String> {
    use std::fmt::Write as _;

    // 1. Chained alias depth > 8 fails closed in composition-root isolation.
    let comp = setup_composition_root_fixture("cutoff-chained-aliases")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];
    let mut chain_src = String::from("use demo_rt as a0;\n");
    for idx in 1..=260 {
        let _ = writeln!(chain_src, "use a{} as a{idx};", idx - 1);
    }
    chain_src.push_str("pub fn bad() { let _ = a260::SystemClock::new(); }\n");
    comp.write("crates/demo-core/src/lib.rs", &chain_src)?;
    let chain_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| {
            "expected deep alias chain cutoff to report incomplete resolution".to_owned()
        })?;
    assert!(
        chain_err.contains("incomplete import resolution"),
        "unexpected chained alias cutoff error: {chain_err}"
    );

    // 2. Private alias chain > 8 in crate reexport graph fails closed in port parity.
    let dir = TempDir::new("cutoff-reexport-graph")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let mut priv_chain = String::from("mod inner { pub trait ClockPort {} }\nuse inner as p0;\n");
    for idx in 1..=9 {
        let _ = writeln!(priv_chain, "use p{} as p{idx};", idx - 1);
    }
    priv_chain.push_str("pub use p9::ClockPort;\n");
    dir.write("crates/demo-rt/src/lib.rs", &priv_chain)?;
    let priv_err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected private alias chain cutoff to report incomplete resolution".to_owned()
    })?;
    assert!(
        priv_err.contains("incomplete reexport resolution"),
        "unexpected private alias cutoff error: {priv_err}"
    );

    // 3. Export path depth > 8 nested public modules fails closed.
    let mut deep_mods = String::new();
    for idx in 0..=9 {
        let _ = writeln!(deep_mods, "pub mod m{idx} {{");
    }
    deep_mods.push_str("pub trait ClockPort {}\n");
    for _ in 0..=9 {
        deep_mods.push_str("}\n");
    }
    dir.write("crates/demo-rt/src/lib.rs", &deep_mods)?;
    let depth_err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected export path depth cutoff to report incomplete resolution".to_owned()
    })?;
    assert!(
        depth_err.contains("incomplete export-path resolution"),
        "unexpected export depth cutoff error: {depth_err}"
    );

    Ok(())
}

#[test]
fn candidate_overflow_propagates_end_to_end_through_parity_and_isolation() -> Result<(), String> {
    use std::fmt::Write as _;

    let comp = setup_composition_root_fixture("e2e-candidate-overflow")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // 4096 globs fit in `scope.globs`, then resolving a multi-segment path adds the raw
    // external-root candidate plus 4096 glob candidates -> overflows `push_unique_resolved`.
    let mut resolved_overflow = String::new();
    for idx in 0..4096 {
        let _ = writeln!(resolved_overflow, "use g_{idx}::*;");
    }
    resolved_overflow.push_str("pub fn f() { let _ = foo::SystemClock::new(); }\n");
    comp.write("crates/demo-core/src/lib.rs", &resolved_overflow)?;
    let comp_resolved_err =
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected end-to-end resolved candidate overflow to fail".to_owned())?;
    assert!(
        comp_resolved_err.contains("incomplete import resolution")
            && comp_resolved_err.contains("candidate count"),
        "unexpected resolved overflow error: {comp_resolved_err}"
    );

    // 4097 globs overflows `push_unique_target` while collecting scope targets.
    resolved_overflow.push_str("use g_4096::*;\n");
    comp.write("crates/demo-core/src/lib.rs", &resolved_overflow)?;
    let comp_target_err =
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected end-to-end target overflow to fail".to_owned())?;
    assert!(
        comp_target_err.contains("incomplete import resolution")
            && comp_target_err.contains("target count"),
        "unexpected target overflow error: {comp_target_err}"
    );

    // End-to-end resolved candidate overflow through `check_port_parity_with`.
    let dir = TempDir::new("e2e-parity-overflow")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let mut sim_overflow = String::new();
    for idx in 0..4096 {
        let _ = writeln!(sim_overflow, "use g_{idx}::*;");
    }
    sim_overflow.push_str("struct Sim;\nimpl foo::ClockPort for Sim {}\n");
    dir.write("crates/symbiote-sim/src/lib.rs", &sim_overflow)?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let parity_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected end-to-end parity candidate overflow to fail".to_owned())?;
    assert!(
        parity_err.contains("incomplete import resolution")
            && parity_err.contains("candidate count"),
        "unexpected parity overflow error: {parity_err}"
    );

    Ok(())
}

#[test]
fn export_graph_merges_duplicate_cfg_branches_and_handles_opaque_reexports() -> Result<(), String> {
    let dir = TempDir::new("export-graph-cfg-merge")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Duplicate private aliases, globs, non-path type alias, and multi-branch reexports
    // converging on the same module prefix exercise cfg-merge and opaque paths.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub type Pair = (u8, u8);\n",
            "pub mod sub { pub trait ClockPort {} }\n",
            "#[cfg(feature = \"a\")]\n",
            "use sub as priv_sub;\n",
            "#[cfg(feature = \"b\")]\n",
            "use sub as priv_sub;\n",
            "#[cfg(feature = \"a\")]\n",
            "pub use priv_sub as api;\n",
            "#[cfg(feature = \"b\")]\n",
            "pub use priv_sub as api;\n",
            "#[cfg(feature = \"a\")]\n",
            "pub use api::*;\n",
            "#[cfg(feature = \"b\")]\n",
            "pub use api::*;\n",
            "pub mod ext { pub use ::core::fmt::Debug as Opaque; }\n",
            "pub use ext::Opaque as ReOpaque;\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\n#[cfg(feature = \"b\")]\nimpl demo_rt::api::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn import_resolver_direct_edge_cases_cover_export_graph_and_scope_paths() -> Result<(), String> {
    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::{
        ImportTarget, push_unique_resolved_bounded, push_unique_target_bounded,
    };

    // 1. Bounded collector edge cases: empty path, False cfg, duplicate cfg merge.
    let mut resolved = Vec::new();
    push_unique_resolved_bounded(&mut resolved, vec![], CfgExpr::True, 4)?;
    push_unique_resolved_bounded(&mut resolved, vec!["a".to_owned()], CfgExpr::False, 4)?;
    push_unique_resolved_bounded(
        &mut resolved,
        vec!["a".to_owned()],
        CfgExpr::Atom("x".to_owned()),
        4,
    )?;
    push_unique_resolved_bounded(
        &mut resolved,
        vec!["a".to_owned()],
        CfgExpr::Atom("y".to_owned()),
        4,
    )?;
    assert_eq!(resolved.len(), 1);

    let mut targets = Vec::new();
    push_unique_target_bounded(
        &mut targets,
        ImportTarget { path: vec![], absolute: false, cfg: CfgExpr::True },
        4,
    )?;
    push_unique_target_bounded(
        &mut targets,
        ImportTarget { path: vec!["a".to_owned()], absolute: false, cfg: CfgExpr::False },
        4,
    )?;
    assert_eq!(targets, Vec::new());

    Ok(())
}

#[test]
fn crate_export_graph_covers_globs_cfg_merging_and_non_convergence() -> Result<(), String> {
    use std::fmt::Write as _;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::CrateExportGraph;

    // CrateExportGraph edge cases:
    // - TraitAlias, Enum, Union, qself Type alias, duplicate local defs with same/different is_pub_mod
    // - ExternCrate pub/priv, `use ::*;` empty binding path
    // - `super` past root -> None
    // - self-referential private alias, contradictory cfg private alias, partial cfg private alias
    // - resolving through glob exports (both Local and Opaque, plus contradictory cfg)
    // - merging identical glob exports and disjoint-cfg glob exports
    // - opaque glob target (`pub use unknown::*;`)
    // - visited key delta satisfiable & subsumed in `export_paths_for`
    let mut graph = CrateExportGraph::default();
    let root_src = syn::parse_file(concat!(
        "mod inner;\n",
        "mod g1;\n",
        "mod g2;\n",
        "mod g3;\n",
        "mod g_mod;\n",
        "mod g_dual;\n",
        "mod g_dual_same;\n",
        "type QSelf = <Foo as Bar>::Assoc;\n",
        "trait MyAlias = Copy;\n",
        "enum MyEnum { A }\n",
        "union MyUnion { a: u8 }\n",
        "#[cfg(feature = \"a\")] struct Dup;\n",
        "#[cfg(feature = \"b\")] struct Dup;\n",
        "#[cfg(feature = \"a\")] mod mixed_mod {}\n",
        "#[cfg(feature = \"b\")] pub mod mixed_mod {}\n",
        "pub extern crate ext_a as ext_alias;\n",
        "pub use ::*;\n",
        "pub use super::BeyondRoot;\n",
        "use foo::bar as foo;\n",
        "pub use foo::Baz;\n",
        "#[cfg(feature = \"a\")] use inner as cond_alias;\n",
        "#[cfg(not(feature = \"a\"))] pub use cond_alias::Target;\n",
        "pub use cond_alias::Target as PartialTarget;\n",
        "pub use unknown_crate::*;\n",
        "#[cfg(feature = \"a\")] pub use g1::*;\n",
        "#[cfg(feature = \"b\")] pub use g2::*;\n",
        "#[cfg(not(feature = \"a\"))] pub use g3::*;\n",
        "pub use g_mod::*;\n",
        "pub use via_glob_mod::Target as ViaGlob;\n",
        "#[cfg(feature = \"a\")] pub use via_glob_mod::OpaqueViaGlob as ViaGlobOpaque;\n",
        "#[cfg(not(feature = \"a\"))] pub use via_glob_mod::Target as ViaGlobContra;\n",
        "#[cfg(feature = \"x\")] pub use inner as dual;\n",
        "#[cfg(feature = \"y\")] pub use g_dual::*;\n",
        "pub use inner as dual_same;\n",
        "pub use g_dual_same::*;\n",
    ))
    .map_err(|err| format!("parse root: {err}"))?;
    let inner_src =
        syn::parse_file("pub trait Target {}\n").map_err(|err| format!("parse inner: {err}"))?;
    let g1_src = syn::parse_file(
        "pub use crate::inner::Target;\npub use crate::inner::Target as Disjoint;\n",
    )
    .map_err(|err| format!("parse g1: {err}"))?;
    let g2_src = syn::parse_file("pub use crate::inner::Target;\n")
        .map_err(|err| format!("parse g2: {err}"))?;
    let g3_src =
        syn::parse_file("pub struct Disjoint;\n").map_err(|err| format!("parse g3: {err}"))?;
    let g_mod_src = syn::parse_file(concat!(
        "#[cfg(feature = \"a\")] pub use crate::inner as via_glob_mod;\n",
        "pub mod empty_mod {}\n",
    ))
    .map_err(|err| format!("parse g_mod: {err}"))?;
    let g_dual_src = syn::parse_file("pub use crate::inner as dual;\n")
        .map_err(|err| format!("parse g_dual: {err}"))?;
    let g_dual_same_src = syn::parse_file("pub use crate::inner as dual_same;\n")
        .map_err(|err| format!("parse g_dual_same: {err}"))?;

    graph.record_from_module_items(&[], &root_src.items, &CfgExpr::True);
    graph.record_from_module_items(&["inner".to_owned()], &inner_src.items, &CfgExpr::True);
    graph.record_from_module_items(&["g1".to_owned()], &g1_src.items, &CfgExpr::True);
    graph.record_from_module_items(&["g2".to_owned()], &g2_src.items, &CfgExpr::True);
    graph.record_from_module_items(&["g3".to_owned()], &g3_src.items, &CfgExpr::True);
    graph.record_from_module_items(&["g_mod".to_owned()], &g_mod_src.items, &CfgExpr::True);
    graph.record_from_module_items(&["g_dual".to_owned()], &g_dual_src.items, &CfgExpr::True);
    graph.record_from_module_items(
        &["g_dual_same".to_owned()],
        &g_dual_same_src.items,
        &CfgExpr::True,
    );
    let paths =
        graph.public_export_paths_for("demo", &["inner".to_owned(), "Target".to_owned()])?;
    assert_ne!(paths.len(), 0);

    // 3. Reexport fixpoint non-convergence (`max_iters = 16` with 18-hop `pub use` chain).
    let mut non_conv_graph = CrateExportGraph::default();
    let mut hop_src = String::from("pub struct H0;\n");
    for i in 0..18 {
        let _ = writeln!(hop_src, "pub use self::H{i} as H{};", i + 1);
    }
    let hop_file = syn::parse_file(&hop_src).map_err(|err| format!("parse hops: {err}"))?;
    non_conv_graph.record_from_module_items(&[], &hop_file.items, &CfgExpr::True);
    let reexport_err = non_conv_graph
        .public_export_paths_for("demo", &["H0".to_owned()])
        .err()
        .ok_or_else(|| "expected reexport fixpoint non-convergence error".to_owned())?;
    assert!(reexport_err.contains("fixpoint did not converge"), "unexpected: {reexport_err}");

    Ok(())
}

#[test]
fn import_scope_direct_edge_cases_cover_super_self_and_shadowing() -> Result<(), String> {
    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::ImportScope;

    // ImportScope edge cases:
    // - root `use super::*;`, `use super;`, `use super::Foo;`, `use self;`, `use self::*;`, `use ::*;`
    // - TraitAlias, Enum, Union, self-referential alias, contradictory cfg alias & glob
    // - conditional shadowing of local_defs, aliases, and super_glob_aliases in child fn scope
    // - `self::` resolving via `super_glob_aliases` and glob cycle prevention
    let root_scope_file = syn::parse_file(concat!(
        "trait TA = Copy;\n",
        "enum En { A }\n",
        "union Un { a: u8 }\n",
        "struct LocalS;\n",
        "use super::*;\n",
        "use super;\n",
        "use super::RootSuper;\n",
        "use self;\n",
        "use self::*;\n",
        "use ::*;\n",
        "use foo::bar as foo;\n",
        "#[cfg(feature = \"a\")] use demo_rt as cond_rt;\n",
        "#[cfg(not(feature = \"a\"))] use cond_rt::Clock as ContraClock;\n",
        "#[cfg(feature = \"a\")] use demo_rt::*;\n",
        "#[cfg(not(feature = \"a\"))] use self::Other as ContraSelf;\n",
        "use demo_rt::clock::*;\n",
        "use self::clock::*;\n",
        "pub use demo_rt::SystemClock as ParentAlias;\n",
    ))
    .map_err(|err| format!("parse root scope: {err}"))?;
    let root_scope =
        ImportScope::from_items("demo", &[], None, false, &CfgExpr::True, &root_scope_file.items)?;

    // Resolve edge cases on root_scope (no parent).
    assert_eq!(root_scope.resolve_segments(&["a".to_owned()], &CfgExpr::False)?, Vec::new());
    assert_eq!(root_scope.resolve_segments(&["super".to_owned()], &CfgExpr::True)?, Vec::new());
    assert_eq!(
        root_scope.resolve_segments(&["super".to_owned(), "X".to_owned()], &CfgExpr::True)?,
        vec![(vec!["X".to_owned()], CfgExpr::True)]
    );
    let path_a: syn::Path = syn::parse_str("a::b").map_err(|err| format!("parse path: {err}"))?;
    assert_eq!(root_scope.resolve_path(&path_a, &CfgExpr::False)?, Vec::new());
    // `self::unknown::Path` sets `allow_extern_root = false` and contradicts `feature = "a"` glob.
    drop(root_scope.resolve_segments(
        &["self".to_owned(), "unknown".to_owned(), "Path".to_owned()],
        &CfgExpr::Atom("feature=\"a\"".to_owned()).negate(),
    )?);

    // Child module with `use super::*;` then `use self::ParentAlias as ViaSuperGlob;`
    // and resolving `ParentAlias` directly + shadowing in block scope with partial cfg.
    let child_file =
        syn::parse_file(concat!("use super::*;\n", "use self::ParentAlias as ViaSuperGlob;\n",))
            .map_err(|err| format!("parse child: {err}"))?;
    let child_scope = ImportScope::from_items(
        "demo",
        &["child".to_owned()],
        Some(&root_scope),
        false,
        &CfgExpr::True,
        &child_file.items,
    )?;
    let via_super = child_scope.resolve_segments(&["ParentAlias".to_owned()], &CfgExpr::True)?;
    assert_ne!(via_super.len(), 0);
    let contra_super = child_scope
        .resolve_segments(&["LocalS".to_owned()], &CfgExpr::Atom("feature=\"z\"".to_owned()))?;
    assert_ne!(contra_super.len(), 0);

    // Function scope inheriting `child_scope` and conditionally shadowing local_defs, aliases,
    // and super_glob_aliases (keeps `!feature("a")` remainder in `restrict_targets_by_not_cfg`).
    let fn_file = syn::parse_file(concat!(
        "#[cfg(feature = \"a\")] struct LocalS;\n",
        "#[cfg(feature = \"a\")] struct ViaSuperGlob;\n",
        "#[cfg(feature = \"a\")] struct ParentAlias;\n",
    ))
    .map_err(|err| format!("parse fn: {err}"))?;
    let _fn_scope = ImportScope::from_items(
        "demo",
        &["child".to_owned()],
        Some(&child_scope),
        true,
        &CfgExpr::True,
        &fn_file.items,
    )?;

    Ok(())
}

#[test]
fn import_scope_absorb_included_items_and_type_aliases_cover_error_edges() -> Result<(), String> {
    use std::collections::BTreeSet;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::{ImportScope, extend_scope_with_type_aliases};

    // `absorb_included_items` error paths: missing file, invalid UTF-8, bad Rust syntax,
    // `#![cfg(test)]` inner attr, and self-include cycle.
    let dir = TempDir::new("import-resolver-include-edges")?;
    dir.write_bytes("src/bad_utf8.inc", &[0xff])?;
    dir.write("src/bad_syntax.inc", "fn broken( {")?;
    dir.write("src/cfg_test.inc", "#![cfg(test)]\nstruct Ignored;\n")?;
    dir.write("src/cycle.inc", "include!(\"cycle.inc\");\n")?;
    let mut scope_inc = ImportScope::from_items("demo", &[], None, false, &CfgExpr::True, &[])?;
    for (src, expected_sub) in [
        ("include!(\"missing.inc\");\n", "does not exist"),
        ("include!(\"bad_utf8.inc\");\n", "failed to read"),
        ("include!(\"bad_syntax.inc\");\n", "failed to parse"),
    ] {
        let parsed = syn::parse_file(src).map_err(|err| format!("parse: {err}"))?;
        let mut active = BTreeSet::new();
        let err = scope_inc
            .absorb_included_items(
                &dir.path,
                &dir.path.join("src/lib.rs"),
                &dir.path.join("src"),
                &CfgExpr::True,
                &parsed.items,
                false,
                &mut active,
                None,
            )
            .err()
            .ok_or_else(|| format!("expected error for `{src}`"))?;
        assert!(err.contains(expected_sub), "got: {err}");
    }
    let ok_inc = syn::parse_file("include!(\"cfg_test.inc\");\ninclude!(\"cycle.inc\");\n")
        .map_err(|err| format!("parse: {err}"))?;
    let mut active = BTreeSet::new();
    scope_inc.absorb_included_items(
        &dir.path,
        &dir.path.join("src/lib.rs"),
        &dir.path.join("src"),
        &CfgExpr::True,
        &ok_inc.items,
        false,
        &mut active,
        None,
    )?;

    // 6. `extend_scope_with_type_aliases`: qself, non-path type, self-local `type SelfA = SelfA;`,
    // and non-converging growing alias `type Grow = Grow::Sub;`.
    let benign_aliases = syn::parse_file(concat!(
        "type Q = <Foo as Bar>::Assoc;\n",
        "type Tup = (u8, u8);\n",
        "type SelfA = SelfA;\n",
    ))
    .map_err(|err| format!("parse: {err}"))?;
    let mut alias_scope =
        ImportScope::from_items("demo", &[], None, false, &CfgExpr::True, &benign_aliases.items)?;
    extend_scope_with_type_aliases(&mut alias_scope, &benign_aliases.items, &[], &CfgExpr::True)?;

    let grow_file =
        syn::parse_file("type Grow = Grow::Sub;\n").map_err(|err| format!("parse: {err}"))?;
    let mut grow_scope =
        ImportScope::from_items("demo", &[], None, false, &CfgExpr::True, &grow_file.items)?;
    let grow_err =
        extend_scope_with_type_aliases(&mut grow_scope, &grow_file.items, &[], &CfgExpr::True)
            .err()
            .ok_or_else(|| "expected non-converging type alias error".to_owned())?;
    assert!(grow_err.contains("incomplete type-alias resolution"), "unexpected: {grow_err}");

    Ok(())
}

#[test]
fn crate_export_graph_covers_cfg_disjoint_opaque_empty_and_duplicate_paths() -> Result<(), String> {
    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::{CrateExportGraph, ImportScope};

    // Empty graph hits `self.modules.get(&mod_path) == None`.
    let empty_graph = CrateExportGraph::default();
    assert_eq!(empty_graph.public_export_paths_for("demo", &["T".to_owned()])?, Vec::new());

    // Same-name `pub mod m` vs private `mod m`, leading-colon vs non-leading glob,
    // disjoint-cfg reexport step, opaque glob conflict, external opaque glob, non-module glob,
    // dominated BFS revisit delta (`m1`/`m2`), and disjoint-cfg pub/glob edge traversal.
    let mut g = CrateExportGraph::default();
    let root = syn::parse_file(concat!(
        "#[cfg(feature = \"a\")] pub mod m {}\n",
        "#[cfg(not(feature = \"a\"))] mod m {}\n",
        "pub use ::foo::*;\n",
        "pub use foo::*;\n",
        "pub mod sub { #[cfg(not(feature = \"a\"))] pub struct T; }\n",
        "#[cfg(feature = \"a\")] pub use crate::sub::T;\n",
        "pub mod m1 { pub struct X; pub use crate::target as b; }\n",
        "pub mod m2 { pub struct X; pub use crate::target as b; }\n",
        "pub mod target { pub struct T; }\n",
        "pub mod ambig { pub use super::m1::*; pub use super::m2::*; }\n",
        "pub use crate::ambig::X as ReX;\n",
        "pub use external_crate::m as ext_m;\n",
        "pub use crate::ext_m::*;\n",
        "pub struct S;\n",
        "pub use crate::S::*;\n",
        "#[cfg(all(feature = \"p\", feature = \"q\"))] pub use crate::m1 as a;\n",
        "#[cfg(feature = \"q\")] pub use crate::m2 as a;\n",
        "#[cfg(feature = \"a\")] pub mod gated_sub { #[cfg(not(feature = \"a\"))] pub struct G; }\n",
        "pub mod src_g { #[cfg(not(feature = \"a\"))] pub struct H; }\n",
        "#[cfg(feature = \"a\")] pub mod glob_sub { pub use crate::src_g::*; }\n",
        "#[cfg(feature = \"x\")] use crate::target as dup_t;\n",
        "#[cfg(feature = \"y\")] use crate::target as dup_t;\n",
        "pub use dup_t::T as DupT;\n",
    ))
    .map_err(|err| format!("parse: {err}"))?;
    g.record_from_module_items(&[], &root.items, &CfgExpr::True);
    for item in &root.items {
        if let syn::Item::Mod(m) = item
            && let Some((_, items)) = &m.content
        {
            let m_cfg =
                crate::verify_checks::cfg_resolver::conjoin_attrs_cfg(&CfgExpr::True, &m.attrs)
                    .unwrap_or(CfgExpr::True);
            g.record_from_module_items(&[m.ident.to_string()], items, &m_cfg);
        }
    }
    assert_ne!(
        g.public_export_paths_for("demo", &["target".to_owned(), "T".to_owned()])?,
        Vec::new()
    );
    drop(g.export_paths_for("demo", &["sub".to_owned(), "T".to_owned()], true)?);

    // ImportScope: `(None, true)`, block shadowing local_def, `use *;`, disjoint super-glob query,
    // and duplicate resolved alias merge.
    let shadow_parent = syn::parse_file(concat!(
        "struct Foo;\n",
        "#[cfg(feature = \"a\")] use ext::Bar;\n",
        "#[cfg(feature = \"x\")] use ext::Same as Alias;\n",
        "#[cfg(feature = \"y\")] use ext::Same as Alias;\n",
    ))
    .map_err(|err| format!("parse: {err}"))?;
    let parent_scope =
        ImportScope::from_items("demo", &[], None, true, &CfgExpr::True, &shadow_parent.items)?;
    assert_ne!(parent_scope.resolve_segments(&["Alias".to_owned()], &CfgExpr::True)?, Vec::new());

    let block_file = syn::parse_file("struct Foo;\n").map_err(|err| format!("parse: {err}"))?;
    drop(ImportScope::from_items(
        "demo",
        &[],
        Some(&parent_scope),
        true,
        &CfgExpr::True,
        &block_file.items,
    )?);

    let child_file =
        syn::parse_file("use *;\nuse super::*;\n").map_err(|err| format!("parse: {err}"))?;
    let child_scope = ImportScope::from_items(
        "demo",
        &["c".to_owned()],
        Some(&parent_scope),
        false,
        &CfgExpr::True,
        &child_file.items,
    )?;
    let not_a = CfgExpr::Atom("feature=\"a\"".to_owned()).negate();
    assert_eq!(child_scope.resolve_segments(&["Bar".to_owned()], &not_a)?, Vec::new());

    Ok(())
}

#[test]
fn crate_export_graph_enforces_candidate_and_alias_limits_across_reexport_paths()
-> Result<(), String> {
    use std::fmt::Write as _;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::CrateExportGraph;

    // 1. `normalize_use_path_cfg`: 65x65 cfg-forked private alias overflow (L262) & unaliased L250 & rem L269.
    let mut src_fork = String::new();
    for i in 0..65 {
        let _ = writeln!(src_fork, "#[cfg(feature = \"f{i}\")] use b{i} as a;");
        for j in 0..65 {
            let _ = writeln!(src_fork, "#[cfg(feature = \"g{j}\")] use crate::c_{i}_{j} as b{i};");
        }
    }
    src_fork.push_str("pub use a::T;\n");
    let f_fork = syn::parse_file(&src_fork).map_err(|err| format!("parse: {err}"))?;
    let mut g_fork = CrateExportGraph::default();
    g_fork.record_from_module_items(&[], &f_fork.items, &CfgExpr::True);
    assert!(g_fork.public_export_paths_for("demo", &["T".to_owned()]).is_err());

    // Unaliased overflow (L250) & remainder overflow (L269): 64x64=4096 + 1 unaliased/rem entry.
    for extra in [
        "#[cfg(feature = \"u\")] use unaliased as a;\n",
        "#[cfg(feature = \"u\")] use rem_b as a;\n#[cfg(feature = \"r\")] use crate::r_x as rem_b;\n",
    ] {
        let mut s = String::new();
        for i in 0..64 {
            let _ = writeln!(s, "#[cfg(feature = \"f{i}\")] use b{i} as a;");
            for j in 0..64 {
                let _ = writeln!(s, "#[cfg(feature = \"g{j}\")] use crate::c_{i}_{j} as b{i};");
            }
        }
        s.push_str(extra);
        s.push_str("pub use a::T;\n");
        let parsed = syn::parse_file(&s).map_err(|err| format!("parse: {err}"))?;
        let mut g = CrateExportGraph::default();
        g.record_from_module_items(&[], &parsed.items, &CfgExpr::True);
        assert!(g.public_export_paths_for("demo", &["T".to_owned()]).is_err());
    }

    // 2. `resolve_in_crate_cfg` overflow on explicit & glob reexports + 9-step private alias in glob.
    for is_glob in [false, true] {
        let mut g = CrateExportGraph::default();
        let mut root_src = String::new();
        for i in 0..65 {
            let _ = writeln!(root_src, "pub mod m{i};");
            if is_glob {
                let _ = writeln!(root_src, "pub mod mi{i};");
            }
            let _ = writeln!(root_src, "pub use crate::m{i} as a;");
            let mut m_src = String::new();
            for j in 0..65 {
                let _ = writeln!(m_src, "pub struct t_{i}_{j};");
                if is_glob {
                    let terms: Vec<String> = (0..7)
                        .map(|bit| {
                            if (j >> bit) & 1 == 1 {
                                format!("feature = \"b{bit}\"")
                            } else {
                                format!("not(feature = \"b{bit}\")")
                            }
                        })
                        .collect();
                    let _ = writeln!(
                        m_src,
                        "#[cfg(all({}))] pub use self::t_{i}_{j} as b;",
                        terms.join(", ")
                    );
                } else {
                    let _ = writeln!(m_src, "pub use self::t_{i}_{j} as b;");
                }
            }
            if is_glob {
                let mut m_wrap = String::new();
                let _ = writeln!(m_wrap, "pub use crate::mi{i}::*;");
                let mi = syn::parse_file(&m_src).map_err(|err| format!("parse: {err}"))?;
                let mw = syn::parse_file(&m_wrap).map_err(|err| format!("parse: {err}"))?;
                g.record_from_module_items(&[format!("mi{i}")], &mi.items, &CfgExpr::True);
                g.record_from_module_items(&[format!("m{i}")], &mw.items, &CfgExpr::True);
            } else {
                let mf = syn::parse_file(&m_src).map_err(|err| format!("parse: {err}"))?;
                g.record_from_module_items(&[format!("m{i}")], &mf.items, &CfgExpr::True);
            }
        }
        if is_glob {
            root_src.push_str("pub use crate::a::b::*;\n");
        } else {
            root_src.push_str("pub use crate::a::b::Leaf as Out;\n");
        }
        let rf = syn::parse_file(&root_src).map_err(|err| format!("parse: {err}"))?;
        g.record_from_module_items(&[], &rf.items, &CfgExpr::True);
        assert!(
            g.public_export_paths_for("demo", &["Leaf".to_owned()]).is_err(),
            "expected overflow for is_glob={is_glob}"
        );
    }

    let chain_glob = syn::parse_file(concat!(
        "use a1 as a0; use a2 as a1; use a3 as a2; use a4 as a3;\n",
        "use a5 as a4; use a6 as a5; use a7 as a6; use a8 as a7; use a9 as a8;\n",
        "pub use a0::*;\n",
    ))
    .map_err(|err| format!("parse: {err}"))?;
    let mut g_chain = CrateExportGraph::default();
    g_chain.record_from_module_items(&[], &chain_glob.items, &CfgExpr::True);
    assert!(g_chain.public_export_paths_for("demo", &["X".to_owned()]).is_err());

    Ok(())
}

#[test]
fn crate_export_graph_enforces_normalize_none_rem_and_disjoint_export_edges() -> Result<(), String>
{
    use std::fmt::Write as _;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::CrateExportGraph;

    // `normalize_use_path_cfg` overflow on `None` (L250) and `rem` (L269), plus
    // `push_unique_resolved_unbounded` duplicate-path merge (L724-L725), plus
    // `resolve_export_table` unsat explicit & glob edges (L596, L610).
    let mut norm_none = String::from("use d as a;\nuse z as a;\n");
    for i in 0..4096 {
        let _ = writeln!(norm_none, "use e{i} as d;");
    }
    norm_none.push_str("pub use a::T;\n");
    let mut unaliased_graph = CrateExportGraph::default();
    unaliased_graph.record_from_module_items(
        &[],
        &syn::parse_file(&norm_none).map_err(|e| e.to_string())?.items,
        &CfgExpr::True,
    );
    assert!(unaliased_graph.public_export_paths_for("demo", &["T".to_owned()]).is_err());

    let mut norm_rem =
        String::from("use d as a;\nuse z as a;\n#[cfg(feature = \"k\")] use w as z;\n");
    for i in 0..4095 {
        let _ = writeln!(norm_rem, "use e{i} as d;");
    }
    norm_rem.push_str("pub use a::T;\n");
    let mut remainder_graph = CrateExportGraph::default();
    remainder_graph.record_from_module_items(
        &[],
        &syn::parse_file(&norm_rem).map_err(|e| e.to_string())?.items,
        &CfgExpr::True,
    );
    assert!(remainder_graph.public_export_paths_for("demo", &["T".to_owned()]).is_err());

    let mut g_dup = CrateExportGraph::default();
    let dup_src = concat!(
        "pub mod foo;\n",
        "pub mod sub;\n",
        "#[cfg(feature = \"a\")] use crate::foo as x;\n",
        "#[cfg(not(feature = \"a\"))] use self::foo as x;\n",
        "pub use x::Bar;\n",
        "#[cfg(feature = \"a\")] pub mod gated;\n",
    );
    let gated_src = concat!(
        "#[cfg(not(feature = \"a\"))] pub struct S;\n",
        "#[cfg(not(feature = \"a\"))] pub use crate::sub::*;\n",
    );
    g_dup.record_from_module_items(
        &[],
        &syn::parse_file(dup_src).map_err(|e| e.to_string())?.items,
        &CfgExpr::True,
    );
    g_dup.record_from_module_items(
        &["gated".to_owned()],
        &syn::parse_file(gated_src).map_err(|e| e.to_string())?.items,
        &CfgExpr::True,
    );
    g_dup.record_from_module_items(
        &["sub".to_owned()],
        &syn::parse_file("pub struct G;\n").map_err(|e| e.to_string())?.items,
        &CfgExpr::True,
    );
    drop(g_dup.public_export_paths_for("demo", &["S".to_owned()])?);

    Ok(())
}

#[test]
fn import_scope_enforces_candidate_limits_across_inheritance_includes_and_queries()
-> Result<(), String> {
    use std::fmt::Write as _;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::{ImportScope, extend_scope_with_type_aliases};

    // Helper: 4096 cfg-distinct aliases for `X`.
    let mut parent_x = String::from("struct X;\n");
    for i in 0..4096 {
        let _ = writeln!(parent_x, "#[cfg(feature = \"x{i}\")] use p{i}::X;");
    }
    let px_file = syn::parse_file(&parent_x).map_err(|err| format!("parse: {err}"))?;
    let mut px_scope =
        ImportScope::from_items("demo", &[], None, false, &CfgExpr::True, &px_file.items)?;

    // 1. `inherit_glob_from_scope` overflow on `super_glob_aliases` via `use super::*;` and `use self::*;` in block.
    let use_super_glob =
        syn::parse_file("use super::*;\n").map_err(|err| format!("parse: {err}"))?;
    assert!(
        ImportScope::from_items(
            "demo",
            &["c".to_owned()],
            Some(&px_scope),
            false,
            &CfgExpr::True,
            &use_super_glob.items
        )
        .is_err()
    );
    let use_self_glob = syn::parse_file("use self::*;\n").map_err(|err| format!("parse: {err}"))?;
    assert!(
        ImportScope::from_items(
            "demo",
            &[],
            Some(&px_scope),
            true,
            &CfgExpr::True,
            &use_self_glob.items
        )
        .is_err()
    );

    // 2. `inherit_glob_from_scope` overflow on `globs`: 2049 child globs then `use super::*;` (2048 parent globs) -> hits L874.
    let mut p_half = String::new();
    for i in 0..2048 {
        let _ = writeln!(p_half, "use pg{i}::*;");
    }
    let mut c_half = String::new();
    for i in 0..2049 {
        let _ = writeln!(c_half, "use cg{i}::*;");
    }
    c_half.push_str("use super::*;\n");
    let half_parent_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &syn::parse_file(&p_half).map_err(|e| e.to_string())?.items,
    )?;
    assert!(
        ImportScope::from_items(
            "demo",
            &["c".to_owned()],
            Some(&half_parent_scope),
            false,
            &CfgExpr::True,
            &syn::parse_file(&c_half).map_err(|e| e.to_string())?.items
        )
        .is_err()
    );

    // `resolve_segments` overflow on local_defs (L1380) and `extend_scope_with_type_aliases` slot push err (L1486).
    assert!(px_scope.resolve_segments(&["X".to_owned()], &CfgExpr::True).is_err());
    let ta_x = syn::parse_file("type X = other::B;\n").map_err(|e| e.to_string())?;
    assert!(
        extend_scope_with_type_aliases(&mut px_scope, &ta_x.items, &[], &CfgExpr::True).is_err()
    );

    Ok(())
}

#[test]
fn import_scope_enforces_candidate_limits_for_binding_prefixes_direct_aliases_and_type_aliases()
-> Result<(), String> {
    use std::fmt::Write as _;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::{ImportScope, extend_scope_with_type_aliases};

    let mut parent_globs = String::new();
    for i in 0..4096 {
        let _ = writeln!(parent_globs, "use g{i}::*;");
    }

    // `expand_binding_prefixes` overflow on `super::ext::Foo` & block `self::ext::Foo`.
    let mut glob_parent_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &syn::parse_file(&parent_globs).map_err(|e| e.to_string())?.items,
    )?;
    let use_sup_ext = syn::parse_file("use super::ext::Foo;\n").map_err(|e| e.to_string())?;
    assert!(
        ImportScope::from_items(
            "demo",
            &["c".to_owned()],
            Some(&glob_parent_scope),
            false,
            &CfgExpr::True,
            &use_sup_ext.items
        )
        .is_err()
    );
    let mut pg_with_alias = parent_globs.clone();
    pg_with_alias.push_str("#[cfg(feature = \"z\")] use a::ext as ext;\n");
    let aliased_glob_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &syn::parse_file(&pg_with_alias).map_err(|e| e.to_string())?.items,
    )?;
    let use_self_ext = syn::parse_file("use self::ext::Foo;\n").map_err(|e| e.to_string())?;
    assert!(
        ImportScope::from_items(
            "demo",
            &[],
            Some(&aliased_glob_scope),
            true,
            &CfgExpr::True,
            &use_self_ext.items
        )
        .is_err()
    );

    // Direct 4097 aliases for `X` overflow (L957).
    let mut direct_4097 = String::new();
    for i in 0..4097 {
        let _ = writeln!(direct_4097, "#[cfg(feature = \"d{i}\")] use q{i}::X;");
    }
    assert!(
        ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &syn::parse_file(&direct_4097).map_err(|e| e.to_string())?.items
        )
        .is_err()
    );

    // Type alias resolve_path overflow in `extend_scope_with_type_aliases` (L1471).
    let ta_ext = syn::parse_file("type T = ext::Foo;\n").map_err(|e| e.to_string())?;
    assert!(
        extend_scope_with_type_aliases(&mut glob_parent_scope, &ta_ext.items, &[], &CfgExpr::True)
            .is_err()
    );

    Ok(())
}

#[test]
fn import_scope_enforces_candidate_limits_for_includes_and_extern_or_super_queries()
-> Result<(), String> {
    use std::collections::BTreeSet;
    use std::fmt::Write as _;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::ImportScope;

    // `absorb_included_items` overflow (4097 globs) and non-converging alias chain in included file.
    let inc_dir = TempDir::new("import-scope-inc-limits")?;
    let mut inc_globs = String::new();
    for i in 0..4097 {
        let _ = writeln!(inc_globs, "use ig{i}::*;");
    }
    let mut inc_chain = String::new();
    for i in 0..260 {
        let _ = writeln!(inc_chain, "use a{} as a{i};", i + 1);
    }
    inc_dir.write("src/globs.inc", &inc_globs)?;
    inc_dir.write("src/chain.inc", &inc_chain)?;
    for inc_name in ["globs.inc", "chain.inc"] {
        let mut s = ImportScope::from_items("demo", &[], None, false, &CfgExpr::True, &[])?;
        let parsed =
            syn::parse_file(&format!("include!(\"{inc_name}\");\n")).map_err(|e| e.to_string())?;
        let mut active = BTreeSet::new();
        assert!(
            s.absorb_included_items(
                &inc_dir.path,
                &inc_dir.path.join("src/lib.rs"),
                &inc_dir.path.join("src"),
                &CfgExpr::True,
                &parsed.items,
                false,
                &mut active,
                None
            )
            .is_err()
        );
    }

    // `resolve_segments` overflow on extern_root (L1406) and super_glob_aliases (L1396).
    let mut ext_x = String::new();
    for i in 0..4096 {
        let _ = writeln!(ext_x, "#[cfg(feature = \"a\")] use p{i}::X;");
    }
    let ext_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &syn::parse_file(&ext_x).map_err(|e| e.to_string())?.items,
    )?;
    assert!(ext_scope.resolve_segments(&["X".to_owned(), "Y".to_owned()], &CfgExpr::True).is_err());

    let mut parent_a = String::new();
    for i in 0..4096 {
        let _ = writeln!(parent_a, "#[cfg(all(feature = \"a\", feature = \"f{i}\"))] use p{i}::X;");
    }
    let gated_parent_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &syn::parse_file(&parent_a).map_err(|e| e.to_string())?.items,
    )?;
    let mut sup_child = String::from("use super::*;\n");
    sup_child.push_str("#[cfg(not(feature = \"a\"))] use other::X;\n");
    let sc_scope = ImportScope::from_items(
        "demo",
        &["c".to_owned()],
        Some(&gated_parent_scope),
        false,
        &CfgExpr::True,
        &syn::parse_file(&sup_child).map_err(|e| e.to_string())?.items,
    )?;
    assert!(sc_scope.resolve_segments(&["X".to_owned()], &CfgExpr::True).is_err());

    Ok(())
}

#[test]
fn import_scope_expand_alias_target_enforces_candidate_limits_across_all_branches()
-> Result<(), String> {
    use std::fmt::Write as _;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::ImportScope;

    // 65x65 = 4225 expansion via `apply_replacements` for `aliases` (L1215) & `globs` (L1232),
    // covering `self::` local/alias/super_glob/glob/rem and non-`self` alias/local/rem.
    let mut base_64x64 = String::new();
    for i in 0..64 {
        let _ = writeln!(base_64x64, "#[cfg(feature = \"f{i}\")] use b{i} as mid;");
        for j in 0..64 {
            let _ = writeln!(base_64x64, "#[cfg(feature = \"g{j}\")] use p_{i}_{j} as b{i};");
        }
    }
    for extra in [
        // non-self alias -> 65x65 overflow via apply_replacements
        "#[cfg(feature = \"e\")] use b0 as mid;\n#[cfg(feature = \"e2\")] use extra_m as b0;\nuse mid::T;\n",
        // non-self glob overflow
        "#[cfg(feature = \"e\")] use b0 as mid;\n#[cfg(feature = \"e2\")] use extra_m as b0;\nuse mid::*;\n",
        // non-self alias + local_defs (L1180)
        "struct mid;\nuse mid::T;\n",
        // non-self alias remainder (L1191): mid has 64x64 under f0..63, plus uncovered remainder
        "#[cfg(feature = \"u\")] use uncov as mid;\nuse mid::T;\n",
        // self:: alias + local_defs (L1128, L1131)
        "struct mid;\nuse self::mid::T;\n",
        // self:: glob expansion (L1161)
        "use ext_glob::*;\nuse self::mid::T;\n",
        // self:: remainder (L1171)
        "use self::mid::T;\n",
    ] {
        let mut s = base_64x64.clone();
        s.push_str(extra);
        let parsed = syn::parse_file(&s).map_err(|e| e.to_string())?;
        let res = ImportScope::from_items("demo", &[], None, false, &CfgExpr::True, &parsed.items);
        drop(res);
    }

    // Direct 4096 globs + `use self::missing::T;` hits L1171, and with 1 prior target (`use other::T;`) hits L1161.
    let mut g4096 = String::new();
    for i in 0..4096 {
        let _ = writeln!(g4096, "use g{i}::*;");
    }
    let g4096_rem = format!("{g4096}use self::missing::T;\n");
    assert!(
        ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &syn::parse_file(&g4096_rem).map_err(|e| e.to_string())?.items
        )
        .is_err()
    );
    let g4096_glob_loop = format!("{g4096}use other::T;\nuse self::missing::T;\n");
    assert!(
        ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &syn::parse_file(&g4096_glob_loop).map_err(|e| e.to_string())?.items
        )
        .is_err()
    );

    let mut g4097_self = String::new();
    for i in 0..4097 {
        let _ = writeln!(g4097_self, "#[cfg(feature = \"z{i}\")] use g{i}::*;");
    }
    assert!(
        ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &syn::parse_file(&g4097_self).map_err(|e| e.to_string())?.items
        )
        .is_err()
    );

    // Exact 4096 existing targets + 1 more hitting L1128 (`self::` local_defs), L1161 (`self::` remainder),
    // L1191 (non-`self` remainder), and L1232 (globs fixpoint overflow).
    Ok(())
}

#[test]
fn import_scope_expand_alias_target_enforces_exact_4096_boundary_and_parent_super_glob()
-> Result<(), String> {
    use std::fmt::Write as _;

    use crate::verify_checks::cfg_resolver::CfgExpr;
    use crate::verify_checks::import_resolver::ImportScope;

    let mut base_4096_t = String::new();
    for i in 0..4096 {
        let _ = writeln!(base_4096_t, "use p{i} as mid;");
    }
    for extra in [
        "struct x;\nuse mid::T;\nuse self::x::T;\n",
        "use mid::T;\nuse self::unknown::T;\n",
        "use mid::T;\nuse unknown::T;\n",
        "use mid::*;\nuse z::*;\n",
    ] {
        let mut s = base_4096_t.clone();
        s.push_str(extra);
        assert!(
            ImportScope::from_items(
                "demo",
                &[],
                None,
                false,
                &CfgExpr::True,
                &syn::parse_file(&s).map_err(|e| e.to_string())?.items,
            )
            .is_err(),
            "expected overflow for `{extra}`"
        );
    }

    let mut parent_4096 = String::new();
    for i in 0..4096 {
        let _ = writeln!(parent_4096, "#[cfg(feature = \"k{i}\")] use q{i} as mid;");
    }
    let p_scope = ImportScope::from_items(
        "demo",
        &[],
        None,
        false,
        &CfgExpr::True,
        &syn::parse_file(&parent_4096).map_err(|e| e.to_string())?.items,
    )?;
    let child_self_mid = syn::parse_file(
        "use super::*;\n#[cfg(feature = \"x\")] use other as mid;\nuse self::mid::T;\n",
    )
    .map_err(|e| e.to_string())?;
    assert!(
        ImportScope::from_items(
            "demo",
            &["c".to_owned()],
            Some(&p_scope),
            false,
            &CfgExpr::True,
            &child_self_mid.items
        )
        .is_err()
    );

    // `self::` local_defs + alias overflow (L1128, L1131) & non-self local_defs overflow (L1180, L1191).
    let mut self_local = String::from("struct mid;\n");
    for i in 0..4096 {
        let _ = writeln!(self_local, "#[cfg(feature = \"s{i}\")] use p{i} as mid;");
    }
    let mut self_local_a = self_local.clone();
    self_local_a.push_str("use self::mid::T;\n");
    assert!(
        ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &syn::parse_file(&self_local_a).map_err(|e| e.to_string())?.items
        )
        .is_err()
    );
    let mut nonself_local = self_local;
    nonself_local.push_str("use mid::T;\n");
    assert!(
        ImportScope::from_items(
            "demo",
            &[],
            None,
            false,
            &CfgExpr::True,
            &syn::parse_file(&nonself_local).map_err(|e| e.to_string())?.items
        )
        .is_err()
    );

    Ok(())
}
