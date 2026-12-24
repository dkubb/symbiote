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
