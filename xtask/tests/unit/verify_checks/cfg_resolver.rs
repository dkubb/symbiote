use super::*;

#[test]
fn custom_cargo_roots_resolve_child_modules_relative_to_root_parent() -> Result<(), String> {
    // Port parity: `[lib] path = "src/entry.rs"` resolves `mod child;` to `src/child.rs`,
    // NOT `src/entry/child.rs`, in both trait discovery and simulator impl discovery.
    let dir = TempDir::new("custom-cargo-root-parity")?;
    dir.write(
        "crates/demo-rt/Cargo.toml",
        "[package]\nname = \"demo-rt\"\n\n[lib]\npath = \"src/entry.rs\"\n",
    )?;
    dir.write("crates/demo-rt/src/entry.rs", "pub mod child;\npub use child::ClockPort;\n")?;
    dir.write("crates/demo-rt/src/child.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/demo-rt/src/entry/child.rs", "pub trait OrphanNestedTrait {}\n")?;

    dir.write(
        "crates/symbiote-sim/Cargo.toml",
        "[package]\nname = \"symbiote-sim\"\n\n[lib]\npath = \"src/entry.rs\"\n",
    )?;
    dir.write("crates/symbiote-sim/src/entry.rs", "mod child;\n")?;
    // Only `src/entry/child.rs` exists initially: must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/entry/child.rs",
        "struct FakeClock;\nimpl demo_rt::ClockPort for FakeClock {}\n",
    )?;

    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected disconnected src/entry/child.rs impl to fail parity".to_owned())?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Real sibling `src/child.rs` satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/child.rs",
        "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Composition-root isolation: custom `[lib] path` and `[[bin]] path` resolve `mod child;`
    // to `src/child.rs`.
    let comp = setup_composition_root_fixture("custom-cargo-root-comp")?;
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

    comp.write(
        "crates/demo-core/Cargo.toml",
        "[package]\nname = \"demo-core\"\n\n[lib]\npath = \"src/entry.rs\"\n",
    )?;
    comp.write("crates/demo-core/src/entry.rs", "mod child;\n")?;
    comp.write(
        "crates/demo-core/src/child.rs",
        "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let lib_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected custom lib root child violation to fail".to_owned())?;
    assert!(
        lib_err.contains("crates/demo-core/src/child.rs")
            && lib_err.contains("demo-rt::SystemClock"),
        "unexpected error: {lib_err}"
    );

    comp.write(
            "crates/demo-core/Cargo.toml",
            "[package]\nname = \"demo-core\"\nautolib = false\nautobins = false\n\n[[bin]]\nname = \"tool\"\npath = \"src/custom_bin.rs\"\n",
        )?;
    comp.write("crates/demo-core/src/custom_bin.rs", "mod bin_child;\n")?;
    comp.write(
        "crates/demo-core/src/bin_child.rs",
        "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let bin_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected custom bin root child violation to fail".to_owned())?;
    assert!(
        bin_err.contains("crates/demo-core/src/bin_child.rs")
            && bin_err.contains("demo-rt::SystemClock"),
        "unexpected error: {bin_err}"
    );

    Ok(())
}

#[test]
fn autolib_and_autobins_false_exclude_orphan_default_targets() -> Result<(), String> {
    let dir = TempDir::new("autolib-autobins-false")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    // Orphan `src/lib.rs` in `symbiote-sim` with `autolib = false` must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/Cargo.toml",
        "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct OrphanSim;\nimpl demo_rt::ClockPort for OrphanSim {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/main.rs",
        "struct OrphanBinSim;\nimpl demo_rt::ClockPort for OrphanBinSim {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/bin/extra.rs",
        "struct OrphanExtraSim;\nimpl demo_rt::ClockPort for OrphanExtraSim {}\n",
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected autolib=false and autobins=false orphan targets to fail parity".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Explicit `[[bin]] name = "tool"` (not matching package name) must NOT admit orphan
    // `src/main.rs` when `autobins = false`.
    dir.write(
            "crates/symbiote-sim/Cargo.toml",
            "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n\n[[bin]]\nname = \"tool\"\n",
        )?;
    dir.write("crates/symbiote-sim/src/bin/tool.rs", "fn main() {}\n")?;
    let named_bin_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected named bin not to admit orphan src/main.rs".to_owned())?;
    assert!(named_bin_err.contains("demo-rt::ClockPort"), "unexpected error: {named_bin_err}");

    // Explicit `[lib]` table without `path` still enables default `src/lib.rs`.
    dir.write(
        "crates/symbiote-sim/Cargo.toml",
        "[package]\nname = \"symbiote-sim\"\nautolib = false\nautobins = false\n\n[lib]\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Composition-root isolation also ignores orphan `src/lib.rs` when `autolib = false`.
    let comp = setup_composition_root_fixture("autolib-false-comp")?;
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
    comp.write(
        "crates/demo-core/Cargo.toml",
        "[package]\nname = \"demo-core\"\nautolib = false\nautobins = false\n",
    )?;
    comp.write(
        "crates/demo-core/src/lib.rs",
        "pub fn orphan() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    Ok(())
}

#[test]
fn literal_boolean_cfg_and_cfg_attr_predicates_are_evaluated_explicitly() -> Result<(), String> {
    let dir = TempDir::new("literal-bool-cfg")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // `#[cfg(false)]`, `#[cfg(not(true))]`, and `#[cfg_attr(true, cfg(false))]` must NOT
    // satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(false)]\n",
            "impl demo_rt::ClockPort for () {}\n",
            "#[cfg(not(true))]\n",
            "impl demo_rt::ClockPort for u8 {}\n",
            "#[cfg_attr(true, cfg(false))]\n",
            "impl demo_rt::ClockPort for u16 {}\n",
            "#[cfg_attr(false, path = \"dead_impl.rs\")]\n",
            "mod m;\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/src/dead_impl.rs", "impl demo_rt::ClockPort for u32 {}\n")?;
    dir.write("crates/symbiote-sim/src/m.rs", "")?;
    let false_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected cfg(false) impls not to satisfy parity".to_owned())?;
    assert!(false_err.contains("demo-rt::ClockPort"), "unexpected error: {false_err}");

    // `#[cfg_attr(true, path = "alternate.rs")]` MUST load `alternate.rs` and skip the
    // unreachable default `m.rs`, and `#[cfg_attr(false, cfg(test))]` keeps the impl live.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "#[cfg_attr(true, path = \"alternate.rs\")]\nmod m;\n",
    )?;
    dir.write("crates/symbiote-sim/src/m.rs", "impl demo_rt::ClockPort for u32 {}\n")?;
    dir.write("crates/symbiote-sim/src/alternate.rs", "")?;
    let alt_miss = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected unreachable default m.rs under cfg_attr(true, path=...) to fail".to_owned()
    })?;
    assert!(alt_miss.contains("demo-rt::ClockPort"), "unexpected error: {alt_miss}");

    dir.write(
        "crates/symbiote-sim/src/alternate.rs",
        "#[cfg(true)]\n#[cfg_attr(false, cfg(test))]\nimpl demo_rt::ClockPort for u32 {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Trait discovery also honors `#[cfg_attr(true, path = "alternate.rs")]`.
    dir.write("crates/demo-rt/src/lib.rs", "#[cfg_attr(true, path = \"alt_trait.rs\")]\nmod m;\n")?;
    dir.write("crates/demo-rt/src/m.rs", "pub trait UnreachableTrait {}\n")?;
    dir.write("crates/demo-rt/src/alt_trait.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::m::ClockPort for () {}\n")?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn contradictory_inherited_cfg_and_complementary_cfg_attr_paths_are_excluded() -> Result<(), String>
{
    let dir = TempDir::new("contradictory-inherited-cfg")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Contradictory parent `#[cfg(feature = "x")] mod child;` and child
    // `#[cfg(not(feature = "x"))] impl demo_rt::ClockPort` must NOT satisfy parity.
    dir.write("crates/symbiote-sim/src/lib.rs", "#[cfg(feature = \"x\")]\nmod child;\n")?;
    dir.write(
        "crates/symbiote-sim/src/child.rs",
        "#[cfg(not(feature = \"x\"))]\nimpl demo_rt::ClockPort for () {}\n",
    )?;
    let contra_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected contradictory inherited cfg impl to fail parity".to_owned())?;
    assert!(contra_err.contains("demo-rt::ClockPort"), "unexpected error: {contra_err}");

    // Complementary `cfg_attr` path alternatives make the default `child.rs` unreachable.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg_attr(feature = \"a\", path = \"alt_a.rs\")]\n",
            "#[cfg_attr(not(feature = \"a\"), path = \"alt_b.rs\")]\n",
            "mod child;\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/src/alt_a.rs", "")?;
    dir.write(
        "crates/symbiote-sim/src/alt_b.rs",
        "#[cfg(feature = \"a\")]\nimpl demo_rt::ClockPort for () {}\n",
    )?;
    dir.write("crates/symbiote-sim/src/child.rs", "impl demo_rt::ClockPort for u8 {}\n")?;
    let comp_err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected unreachable default child.rs and contradicted alt_b.rs to fail".to_owned()
    })?;
    assert!(comp_err.contains("demo-rt::ClockPort"), "unexpected error: {comp_err}");

    // Same complementary `cfg_attr` exclusion for trait discovery: unreachable default
    // `ports.rs` must not trigger an unclassified trait error.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "#[cfg_attr(feature = \"a\", path = \"ports_a.rs\")]\n",
            "#[cfg_attr(not(feature = \"a\"), path = \"ports_b.rs\")]\n",
            "pub mod ports;\n",
        ),
    )?;
    dir.write("crates/demo-rt/src/ports_a.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/demo-rt/src/ports_b.rs", "")?;
    dir.write("crates/demo-rt/src/ports.rs", "pub trait UnreachablePort {}\n")?;
    dir.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::ports::ClockPort for () {}\n")?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Composition-root isolation also excludes contradictory inherited cfg blocks.
    let comp = setup_composition_root_fixture("contradictory-cfg-comp")?;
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
    comp.write("crates/demo-core/src/lib.rs", "#[cfg(feature = \"x\")]\nmod child;\n")?;
    comp.write(
            "crates/demo-core/src/child.rs",
            "#[cfg(not(feature = \"x\"))]\npub fn unreachable() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    Ok(())
}

#[test]
fn included_local_declarations_and_imports_update_containing_module_scope() -> Result<(), String> {
    let dir = TempDir::new("included-scope-shadowing")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // `include!("local.inc")` declaring `trait ClockPort {}` MUST shadow `use demo_rt::*;`
    // in the containing module.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "include!(\"local.inc\");\n",
            "struct Sim;\n",
            "impl ClockPort for Sim {}\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/src/local.inc", "trait ClockPort {}\n")?;
    let shadow_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected included local trait ClockPort to shadow demo_rt::*".to_owned())?;
    assert!(shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {shadow_err}");

    // Nested include shadowing (`a.inc` -> `b.inc`) also shadows `demo_rt::*`.
    dir.write("crates/symbiote-sim/src/local.inc", "include!(\"nested.inc\");\n")?;
    dir.write("crates/symbiote-sim/src/nested.inc", "trait ClockPort {}\n")?;
    let nested_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected nested included trait ClockPort to shadow demo_rt::*".to_owned()
        })?;
    assert!(nested_err.contains("demo-rt::ClockPort"), "unexpected error: {nested_err}");

    // Included `use` import makes alias visible to enclosing module impls.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!("include!(\"imports.inc\");\n", "struct Sim;\n", "impl RealClock for Sim {}\n",),
    )?;
    dir.write("crates/symbiote-sim/src/imports.inc", "use demo_rt::ClockPort as RealClock;\n")?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Composition-root isolation: included local struct shadows glob, and included type
    // alias resolves in the containing module.
    let comp = setup_composition_root_fixture("included-scope-comp")?;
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
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "include!(\"shadow.inc\");\n",
            "pub fn ok() { let _ = SystemClock::new(); }\n",
        ),
    )?;
    comp.write(
        "crates/demo-core/src/shadow.inc",
        "struct SystemClock;\nimpl SystemClock { fn new() -> Self { Self } }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!("include!(\"alias.inc\");\n", "pub fn bad() { let _ = IncludedAlias::new(); }\n",),
    )?;
    comp.write("crates/demo-core/src/alias.inc", "type IncludedAlias = demo_rt::SystemClock;\n")?;
    let alias_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected included type alias violation to fail".to_owned())?;
    assert!(
        alias_err.contains("crates/demo-core/src/lib.rs")
            && alias_err.contains("demo-rt::SystemClock"),
        "unexpected error: {alias_err}"
    );

    Ok(())
}

#[test]
fn cfg_parser_accepts_trailing_comma_in_literal_cfg_predicates() -> Result<(), String> {
    let dir = TempDir::new("cfg-trailing-comma")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    for (label, sim_src) in [
        (
            "literal false with trailing comma",
            "struct Sim;\n#[cfg(false,)]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
        (
            "cfg(test,) with trailing comma",
            "struct Sim;\n#[cfg(test,)]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
        (
            "cfg_attr nested cfg(false,) with trailing comma",
            "struct Sim;\n#[cfg_attr(all(), cfg(false,))]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
    ] {
        dir.write("crates/symbiote-sim/src/lib.rs", sim_src)?;
        let err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| format!("expected `{label}` not to satisfy parity"))?;
        assert!(err.contains("demo-rt::ClockPort"), "case `{label}` got unexpected error: {err}");
    }

    // `#[cfg(true,)]` remains reachable and satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\n#[cfg(true,)]\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Malformed trailing tokens after the comma are still rejected by `parse_cfg_expr_tokens`.
    let extra_tokens: proc_macro2::TokenStream =
        "false, extra".parse().map_err(|err| format!("failed to lex test tokens: {err}"))?;
    assert_eq!(super::parse_cfg_expr_tokens(extra_tokens), None);

    Ok(())
}

#[test]
fn dpll_budget_exhaustion_returns_indeterminate_and_blocks_sim_parity() -> Result<(), String> {
    // Eight independent `any(aN, bN)` clauses followed by four contradictory `(c, d)` clauses
    // exhaust the 256-split DPLL budget and must return `Indeterminate` (never `Sat`).
    let hard_cfg = concat!(
        "all(",
        "any(a0, b0), any(a1, b1), any(a2, b2), any(a3, b3), ",
        "any(a4, b4), any(a5, b5), any(a6, b6), any(a7, b7), ",
        "any(c, d), any(c, not(d)), any(not(c), d), any(not(c), not(d))",
        ")"
    );
    let tokens: proc_macro2::TokenStream =
        hard_cfg.parse().map_err(|err| format!("failed to lex hard cfg predicate: {err}"))?;
    let parsed = super::parse_cfg_expr_tokens(tokens)
        .ok_or_else(|| "expected hard cfg predicate to parse".to_owned())?;
    assert_eq!(parsed.satisfiability(), super::Satisfiability::Indeterminate);
    assert!(!parsed.is_definitely_satisfiable());
    assert!(parsed.is_possibly_satisfiable());

    let dir = TempDir::new("dpll-indeterminate-parity")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        &format!("struct Sim;\n#[cfg({hard_cfg})]\nimpl demo_rt::ClockPort for Sim {{}}\n"),
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected indeterminate cfg impl not to credit parity".to_owned())?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // A genuinely satisfiable cfg impl still credits simulator parity.
    dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct Sim;\n#[cfg(all(feature = \"a\", not(feature = \"b\")))]\nimpl demo_rt::ClockPort for Sim {}\n",
        )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn custom_bin_root_resolves_nested_submodules_without_bin_dir_heuristic() -> Result<(), String> {
    let dir = TempDir::new("custom-bin-nested-mod")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write(
        "crates/symbiote-sim/Cargo.toml",
        concat!(
            "[package]\n",
            "name = \"symbiote-sim\"\n",
            "autolib = false\n",
            "autobins = false\n",
            "[[bin]]\n",
            "name = \"tool\"\n",
            "path = \"src/bin/tool.rs\"\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/src/bin/tool.rs", "mod child;\nfn main() {}\n")?;
    dir.write("crates/symbiote-sim/src/bin/child.rs", "mod nested;\n")?;
    // Disconnected `src/bin/nested.rs` must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/bin/nested.rs",
        "struct Disconnected;\nimpl demo_rt::ClockPort for Disconnected {}\n",
    )?;
    dir.write("crates/symbiote-sim/src/bin/child/nested.rs", "pub struct Empty;\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected disconnected src/bin/nested.rs not to satisfy parity".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Actual `src/bin/child/nested.rs` implementation satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/bin/child/nested.rs",
        "struct RealSim;\nimpl demo_rt::ClockPort for RealSim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Same nested module resolution applies to composition-root isolation.
    let comp = setup_composition_root_fixture("custom-bin-nested-comp")?;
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
    comp.write(
        "crates/demo-core/Cargo.toml",
        concat!(
            "[package]\n",
            "name = \"demo-core\"\n",
            "autolib = false\n",
            "autobins = false\n",
            "[[bin]]\n",
            "name = \"tool\"\n",
            "path = \"src/bin/tool.rs\"\n",
        ),
    )?;
    comp.write("crates/demo-core/src/bin/tool.rs", "mod child;\nfn main() {}\n")?;
    comp.write("crates/demo-core/src/bin/child.rs", "mod nested;\n")?;
    comp.write(
        "crates/demo-core/src/bin/nested.rs",
        "pub fn disconnected() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    comp.write("crates/demo-core/src/bin/child/nested.rs", "pub fn clean() {}\n")?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );
    comp.write(
        "crates/demo-core/src/bin/child/nested.rs",
        "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let comp_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected nested src/bin/child/nested.rs construction to fail".to_owned())?;
    assert!(
        comp_err.contains("crates/demo-core/src/bin/child/nested.rs")
            && comp_err.contains("demo-rt::SystemClock"),
        "unexpected error: {comp_err}"
    );

    Ok(())
}

#[test]
fn included_files_resolve_child_modules_relative_to_included_directory() -> Result<(), String> {
    let dir = TempDir::new("included-mod-base-dir")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "use demo_rt::ClockPort as RealClock;\ninclude!(\"generated/items.inc\");\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/generated/items.inc",
        "#[path = \"leaf.rs\"]\nmod child;\n",
    )?;
    // Wrong `src/leaf.rs` must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/leaf.rs",
        "struct Wrong;\nimpl super::RealClock for Wrong {}\n",
    )?;
    dir.write("crates/symbiote-sim/src/generated/leaf.rs", "pub struct Empty;\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected src/leaf.rs not to satisfy parity for included #[path] mod".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Actual `src/generated/leaf.rs` shares enclosing lexical scope (`super::RealClock`)
    // and satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/generated/leaf.rs",
        "struct Right;\nimpl super::RealClock for Right {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Same rule applies to composition-root isolation for included `#[path]` and plain `mod`.
    let comp = setup_composition_root_fixture("included-mod-base-dir-comp")?;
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
    comp.write(
        "crates/demo-core/src/lib.rs",
        "use demo_rt::SystemClock as Real;\ninclude!(\"generated/items.inc\");\n",
    )?;
    comp.write("crates/demo-core/src/generated/items.inc", "#[path = \"leaf.rs\"]\nmod child;\n")?;
    comp.write("crates/demo-core/src/leaf.rs", "pub fn wrong() { let _ = super::Real::new(); }\n")?;
    comp.write("crates/demo-core/src/generated/leaf.rs", "pub fn clean() {}\n")?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );
    comp.write(
        "crates/demo-core/src/generated/leaf.rs",
        "pub fn bad() { let _ = super::Real::new(); }\n",
    )?;
    let comp_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| {
            "expected src/generated/leaf.rs construction to fail isolation".to_owned()
        })?;
    assert!(
        comp_err.contains("crates/demo-core/src/generated/leaf.rs")
            && comp_err.contains("demo-rt::SystemClock"),
        "unexpected error: {comp_err}"
    );

    // Plain `mod plain;` inside an included file also resolves relative to `src/generated/`.
    comp.write("crates/demo-core/src/generated/items.inc", "mod plain;\n")?;
    comp.write(
        "crates/demo-core/src/generated/plain.rs",
        "pub fn bad() { let _ = super::Real::new(); }\n",
    )?;
    let plain_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| {
            "expected src/generated/plain.rs construction to fail isolation".to_owned()
        })?;
    assert!(
        plain_err.contains("crates/demo-core/src/generated/plain.rs")
            && plain_err.contains("demo-rt::SystemClock"),
        "unexpected error: {plain_err}"
    );

    Ok(())
}

#[test]
fn conditional_include_imports_do_not_leak_across_contradictory_cfgs() -> Result<(), String> {
    let dir = TempDir::new("cond-include-import-cfg")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write("crates/symbiote-sim/src/imports.inc", "use demo_rt::ClockPort as Bound;\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(feature = \"x\")]\n",
            "include!(\"imports.inc\");\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "trait Bound {}\n",
            "struct Sim;\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "impl Bound for Sim {}\n",
        ),
    )?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected conditional include import not to leak into contradictory cfg impl".to_owned()
    })?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Direct conditional `use` also must not leak into contradictory `#[cfg(not(...))]` impl.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(feature = \"x\")]\n",
            "use demo_rt::ClockPort as Bound;\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "trait Bound {}\n",
            "struct Sim;\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "impl Bound for Sim {}\n",
        ),
    )?;
    let direct_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected conditional use import not to leak into contradictory cfg impl".to_owned()
        })?;
    assert!(direct_err.contains("demo-rt::ClockPort"), "unexpected error: {direct_err}");

    // Matching `#[cfg(feature = "x")]` on both include and impl satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(feature = \"x\")]\n",
            "include!(\"imports.inc\");\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "trait Bound {}\n",
            "struct Sim;\n",
            "#[cfg(feature = \"x\")]\n",
            "impl Bound for Sim {}\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn conditional_macro_rules_definitions_combine_safety_across_cfg_branches() -> Result<(), String> {
    let dir = TempDir::new("macro-rules-cfg-branches")?;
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

    // Trait-emitting macro under `cfg(feature = "x")` followed by harmless definition under
    // `cfg(not(feature = "x"))` MUST fail closed on unconditional `m!()`.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "#[cfg(feature = \"x\")]\n",
            "macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "macro_rules! m { () => {}; }\n",
            "m!();\n",
        ),
    )?;
    let err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected conditional unsafe macro followed by safe complement to fail closed".to_owned()
    })?;
    assert!(err.contains("unsupported item macro invocation `m!`"), "unexpected error: {err}");

    // Invoking `m!()` exclusively under the safe `cfg(not(feature = "x"))` branch succeeds.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "#[cfg(feature = \"x\")]\n",
            "macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "macro_rules! m { () => {}; }\n",
            "#[cfg(not(feature = \"x\"))]\n",
            "m!();\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn raw_cfg_identifiers_are_normalized_for_test_and_boolean_combinators() -> Result<(), String> {
    let dir = TempDir::new("raw-cfg-idents")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    for (label, sim_src) in [
        ("r#test", "struct Sim;\n#[cfg(r#test)]\nimpl demo_rt::ClockPort for Sim {}\n"),
        ("r#any()", "struct Sim;\n#[cfg(r#any())]\nimpl demo_rt::ClockPort for Sim {}\n"),
        (
            "r#not(r#all())",
            "struct Sim;\n#[cfg(r#not(r#all()))]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
        (
            "r#all(r#test)",
            "struct Sim;\n#[cfg(r#all(r#test))]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
        (
            "cfg_attr with r#all() and r#test",
            "struct Sim;\n#[cfg_attr(r#all(), cfg(r#test))]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
    ] {
        dir.write("crates/symbiote-sim/src/lib.rs", sim_src)?;
        let err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| format!("expected `{label}` not to satisfy parity"))?;
        assert!(err.contains("demo-rt::ClockPort"), "case `{label}` got unexpected error: {err}");
    }

    // `#[cfg(r#all())]` and `#[cfg(r#not(r#test))]` remain satisfiable and credit parity.
    for (label, sim_src) in [
        ("r#all()", "struct Sim;\n#[cfg(r#all())]\nimpl demo_rt::ClockPort for Sim {}\n"),
        (
            "r#not(r#test)",
            "struct Sim;\n#[cfg(r#not(r#test))]\nimpl demo_rt::ClockPort for Sim {}\n",
        ),
    ] {
        dir.write("crates/symbiote-sim/src/lib.rs", sim_src)?;
        assert_eq!(
            super::check_port_parity_with(&dir.path, &manifest),
            Ok(()),
            "expected `{label}` to satisfy parity"
        );
    }

    Ok(())
}
