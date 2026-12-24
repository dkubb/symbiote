use super::*;

#[test]
fn public_trait_manifest_is_sorted_and_unique() {
    for pair in super::PUBLIC_TRAIT_MANIFEST.windows(2) {
        let a = (pair[0].crate_name, pair[0].trait_name);
        let b = (pair[1].crate_name, pair[1].trait_name);
        assert!(a < b, "PUBLIC_TRAIT_MANIFEST unsorted or duplicate: `{a:?}` >= `{b:?}`");
    }
}

#[test]
fn port_parity_rejects_unclassified_pub_trait_and_stale_manifest_entry() -> Result<(), String> {
    let dir = TempDir::new("port-parity-manifest")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub trait PureDomain {}\n#[cfg(test)]\npub trait TestOnlyTrait {}\n",
        )?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "use demo_rt::ClockPort;\nstruct SimClock;\nimpl ClockPort for SimClock {}\n",
    )?;

    let valid_manifest = [
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        },
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "PureDomain",
            kind: super::PublicTraitKind::DomainTrait,
        },
    ];
    assert_eq!(super::check_port_parity_with(&dir.path, &valid_manifest), Ok(()));

    // Adding a new unclassified `pub trait` must fail loudly.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub trait PureDomain {}\npub trait SneakyPort {}\n",
    )?;
    let unclassified_err = super::check_port_parity_with(&dir.path, &valid_manifest)
        .err()
        .ok_or_else(|| "expected unclassified pub trait to fail".to_owned())?;
    assert!(
        unclassified_err.contains("SneakyPort") && unclassified_err.contains("unclassified"),
        "unexpected error: {unclassified_err}"
    );

    // Removing a trait declared in the manifest must fail as a stale entry.
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    let stale_err = super::check_port_parity_with(&dir.path, &valid_manifest)
        .err()
        .ok_or_else(|| "expected stale manifest entry to fail".to_owned())?;
    assert!(
        stale_err.contains("PureDomain") && stale_err.contains("stale"),
        "unexpected error: {stale_err}"
    );

    // Also detect `pub trait` declarations brought in via `include!()`.
    dir.write("crates/demo-rt/src/extra.inc", "pub trait IncludedPort {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub trait PureDomain {}\ninclude!(\"extra.inc\");\n",
    )?;
    let inc_err = super::check_port_parity_with(&dir.path, &valid_manifest)
        .err()
        .ok_or_else(|| "expected included pub trait to fail".to_owned())?;
    assert!(inc_err.contains("IncludedPort"), "unexpected error: {inc_err}");

    Ok(())
}

#[test]
fn port_parity_rejects_missing_or_shadowed_sim_impl_and_accepts_aliases() -> Result<(), String> {
    let dir = TempDir::new("port-parity-sim-impls")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub trait StoragePort {}\npub trait TransportPort {}\n",
    )?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;

    let manifest = [
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: super::PublicTraitKind::Port,
        },
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "StoragePort",
            kind: super::PublicTraitKind::Port,
        },
        super::PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "TransportPort",
            kind: super::PublicTraitKind::Port,
        },
    ];

    // Local shadowing trait (including alongside `use demo_rt::*;`) and `#[cfg(test)]` impl
    // must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use demo_rt::*;\n",
            "trait ClockPort {}\n",
            "struct FakeClock;\n",
            "impl ClockPort for FakeClock {}\n",
            "mod shadowed_super {\n",
            "    use super::*;\n",
            "    trait TransportPort {}\n",
            "    struct LocalTransport;\n",
            "    impl TransportPort for LocalTransport {}\n",
            "}\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use demo_rt::StoragePort;\n",
            "    struct TestStore;\n",
            "    impl StoragePort for TestStore {}\n",
            "}\n",
        ),
    )?;
    let missing_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected missing sim port impls to fail".to_owned())?;
    assert!(
        missing_err.contains("demo-rt::ClockPort")
            && missing_err.contains("demo-rt::StoragePort")
            && missing_err.contains("demo-rt::TransportPort"),
        "unexpected error: {missing_err}"
    );

    // Path-qualified, renamed-trait alias, and aliased-crate `impl` blocks must all pass.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use demo_rt::ClockPort as SimClockTrait;\n",
            "use demo_rt as rt;\n",
            "struct SimClock;\n",
            "impl SimClockTrait for SimClock {}\n",
            "struct SimStore;\n",
            "impl rt::StoragePort for SimStore {}\n",
            "include!(\"transport_impl.inc\");\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/transport_impl.inc",
        "struct SimTransport;\nimpl ::demo_rt::TransportPort for SimTransport {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));
    Ok(())
}

#[test]
fn port_parity_ignores_disconnected_and_test_only_included_or_inner_cfg_files() -> Result<(), String>
{
    let dir = TempDir::new("port-parity-reachability")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    // Disconnected file in `demo-rt/src/` must not trigger an unclassified pub trait error.
    dir.write("crates/demo-rt/src/orphan.rs", "pub trait OrphanTrait {}\n")?;
    // Inner `#![cfg(test)]` module must not register a production trait.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\nmod test_only;\n#[cfg(test)]\nmod test_parent;\n",
    )?;
    dir.write("crates/demo-rt/src/test_only.rs", "#![cfg(test)]\npub trait InnerCfgTrait {}\n")?;
    dir.write("crates/demo-rt/src/test_parent.rs", "mod nested_test;\n")?;
    dir.write("crates/demo-rt/src/test_parent/nested_test.rs", "pub trait NestedTestTrait {}\n")?;

    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    // `#[cfg(test)] include!("test_clock.rs");` and disconnected `orphan_clock.rs` must NOT satisfy parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "#[cfg(test)]\ninclude!(\"test_clock.rs\");\nmod inner_test_clock;\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/test_clock.rs",
        "struct FakeClock;\nimpl demo_rt::ClockPort for FakeClock {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/orphan_clock.rs",
        "struct OrphanClock;\nimpl demo_rt::ClockPort for OrphanClock {}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/inner_test_clock.rs",
        "#![cfg(test)]\nstruct InnerClock;\nimpl demo_rt::ClockPort for InnerClock {}\n",
    )?;

    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];
    let err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected test-only and disconnected sim files to fail parity".to_owned())?;
    assert!(err.contains("demo-rt::ClockPort"), "unexpected error: {err}");

    // Out-of-line `mod child;` must inherit parent `use` alias for `use super::RealPort;`.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "use demo_rt::ClockPort as RealPort;\nmod child;\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/child.rs",
        "use super::RealPort;\nstruct ChildClock;\nimpl RealPort for ChildClock {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));
    Ok(())
}

#[test]
fn port_parity_handles_cfg_any_cfg_attr_concat_literals_and_macro_rules_fail_closed()
-> Result<(), String> {
    let dir = TempDir::new("port-parity-cfg-and-include")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // `#[cfg(any())]` and `#[cfg_attr(all(), cfg(test))]` must NOT credit production parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "#[cfg(any())]\n",
            "impl demo_rt::ClockPort for () {}\n",
            "#[cfg_attr(all(), cfg(test))]\n",
            "impl demo_rt::ClockPort for u8 {}\n",
            "#[cfg_attr(not(test), cfg_attr(all(), cfg(any())))]\n",
            "impl demo_rt::ClockPort for u16 {}\n",
        ),
    )?;
    let cfg_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected cfg(any()) and cfg_attr(all(), cfg(test)) to fail".to_owned())?;
    assert!(cfg_err.contains("demo-rt::ClockPort"), "unexpected error: {cfg_err}");

    // Valid sim impl for the remaining trait-discovery checks.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
    )?;

    // Numeric/char/bool literals inside `include!(concat!(...))` must be discovered.
    dir.write("crates/demo-rt/src/ports1xtrue.inc", "pub trait ConcatPort {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\ninclude!(concat!(\"ports\", 1, 'x', true, \".inc\"));\n",
    )?;
    let concat_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected concat literal include pub trait to fail".to_owned())?;
    assert!(concat_err.contains("ConcatPort"), "unexpected error: {concat_err}");

    // `#[cfg_attr(feature = "alternate", path = "alternate.inc")] mod ports;` must be discovered.
    dir.write("crates/demo-rt/src/ports.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/demo-rt/src/alternate.inc", "pub trait AlternatePort {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "#[cfg_attr(feature = \"alternate\", path = \"alternate.inc\")]\nmod ports;\n",
    )?;
    let alt_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected cfg_attr path alternate module pub trait to fail".to_owned())?;
    assert!(alt_err.contains("AlternatePort"), "unexpected error: {alt_err}");

    // Unsupported `include!` expression must fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\ninclude!(env!(\"OUT_DIR\"));\n",
    )?;
    let inc_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected unsupported include! to fail closed".to_owned())?;
    assert!(inc_err.contains("unsupported `include!`"), "unexpected error: {inc_err}");

    // `macro_rules!` generating a `pub trait` must fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! mk_port { () => { pub trait HiddenPort {} }; }\n",
            "mk_port!();\n",
        ),
    )?;
    let mac_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected macro_rules! trait generator to fail closed".to_owned())?;
    assert!(
        mac_err.contains("unsupported item macro invocation `mk_port!`"),
        "unexpected error: {mac_err}"
    );

    Ok(())
}

#[test]
fn port_parity_rejects_duplicate_pub_trait_names_and_requires_exact_module_path()
-> Result<(), String> {
    let dir = TempDir::new("port-parity-module-identity")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Two distinct `pub trait ClockPort` declarations across modules must NOT collapse.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub mod v2 {\n    pub trait ClockPort {}\n}\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct SimClock;\nimpl demo_rt::ClockPort for SimClock {}\n",
    )?;
    let dup_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected duplicate pub trait in separate modules to fail".to_owned())?;
    assert!(
        dup_err.contains("ambiguous duplicate `pub trait ClockPort`")
            && dup_err.contains("demo-rt::v2"),
        "unexpected error: {dup_err}"
    );

    // Single module-scoped trait without root re-export must reject wrong module path impls.
    dir.write("crates/demo-rt/src/lib.rs", "pub mod v2 {\n    pub trait ClockPort {}\n}\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct SimClock;\nimpl demo_rt::v1::ClockPort for SimClock {}\n",
    )?;
    let wrong_mod_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected wrong module path impl to fail parity".to_owned())?;
    assert!(wrong_mod_err.contains("demo-rt::ClockPort"), "unexpected error: {wrong_mod_err}");

    // Exact defining module path satisfies parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct SimClock;\nimpl demo_rt::v2::ClockPort for SimClock {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn port_parity_resolves_transitive_reexports_and_explicit_glob_shadowing() -> Result<(), String> {
    let dir = TempDir::new("port-parity-reexport-identity")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Explicit external reexport shadows root glob `pub use v2::*;`.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 {\n",
            "    pub trait ClockPort {}\n",
            "    pub struct Marker;\n",
            "}\n",
            "pub use v2::*;\n",
            "pub use std::cmp::Eq as ClockPort;\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "#[derive(PartialEq)]\nstruct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let shadow_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected explicit reexport shadowing root glob to reject demo_rt::ClockPort".to_owned()
        })?;
    assert!(shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {shadow_err}");

    // Leading-colon explicit reexport also shadows root glob.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 { pub trait ClockPort {} }\n",
            "pub use v2::*;\n",
            "pub use ::std::cmp::Eq as ClockPort;\n",
        ),
    )?;
    let leading_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected leading-colon explicit reexport to shadow glob".to_owned())?;
    assert!(leading_err.contains("demo-rt::ClockPort"), "unexpected error: {leading_err}");

    // Intermediate module shadowing propagates to root glob.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 { pub trait ClockPort {} }\n",
            "pub mod mid {\n",
            "    pub use super::v2::*;\n",
            "    pub use std::cmp::Eq as ClockPort;\n",
            "}\n",
            "pub use mid::*;\n",
        ),
    )?;
    let mid_shadow_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected intermediate module shadowing to block root glob".to_owned())?;
    assert!(mid_shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {mid_shadow_err}");

    // Legitimate chained reexport through intermediate module succeeds at both root and mid.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "mod inner { pub trait ClockPort {} }\n",
            "pub mod mid { pub use crate::inner::ClockPort; }\n",
            "pub use mid::ClockPort;\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::mid::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Chained glob reexport through intermediate module also succeeds.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "mod inner { pub trait ClockPort {} }\n",
            "pub mod mid { pub use super::inner::*; }\n",
            "pub use mid::*;\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn conditional_cfg_attr_macro_use_preserves_predicate_scope() -> Result<(), String> {
    let dir = TempDir::new("cond-cfg-attr-macro-use")?;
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

    // Unconditional invocation after `#[cfg_attr(feature = "a", macro_use)]` must fail closed.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "#[cfg_attr(feature = \"a\", macro_use)]\n",
            "mod helpers {\n",
            "    macro_rules! m { () => {}; }\n",
            "}\n",
            "m!();\n",
        ),
    )?;
    let uncond_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected unconditional macro call after conditional macro_use to fail closed"
                .to_owned()
        })?;
    assert!(
        uncond_err.contains("unsupported item macro invocation `m!`"),
        "unexpected error: {uncond_err}"
    );

    // Conditional safe `macro_use` MUST NOT erase an earlier unsafe macro under `not(feature = "a")`.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
            "#[cfg_attr(feature = \"a\", macro_use)]\n",
            "mod helpers {\n",
            "    macro_rules! m { () => {}; }\n",
            "}\n",
            "#[cfg(not(feature = \"a\"))]\n",
            "m!();\n",
        ),
    )?;
    let shadow_err =
        super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
            "expected outer unsafe macro under not(feature = a) to fail closed".to_owned()
        })?;
    assert!(
        shadow_err.contains("unsupported item macro invocation `m!`"),
        "unexpected error: {shadow_err}"
    );

    // Invoking `m!()` under the matching `#[cfg(feature = "a")]` branch succeeds.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "macro_rules! m { () => { pub trait HiddenPort {} }; }\n",
            "#[cfg_attr(feature = \"a\", macro_use)]\n",
            "mod helpers {\n",
            "    macro_rules! m { () => {}; }\n",
            "}\n",
            "#[cfg(feature = \"a\")]\n",
            "m!();\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Out-of-line module with inner `#![cfg_attr(feature = "a", macro_use)]` also scopes exports.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "mod ext_helpers;\n",
            "#[cfg(not(feature = \"a\"))]\n",
            "m!();\n",
        ),
    )?;
    dir.write(
        "crates/demo-rt/src/ext_helpers.rs",
        "#![cfg_attr(feature = \"a\", macro_use)]\nmacro_rules! m { () => {}; }\n",
    )?;
    let ext_err = super::check_port_parity_with(&dir.path, &manifest).err().ok_or_else(|| {
        "expected out-of-line inner cfg_attr macro_use not to export under not(feature = a)"
            .to_owned()
    })?;
    assert!(
        ext_err.contains("unsupported item macro invocation `m!`"),
        "unexpected error: {ext_err}"
    );

    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "mod ext_helpers;\n",
            "#[cfg(feature = \"a\")]\n",
            "m!();\n",
        ),
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn conditional_pub_use_reexports_retain_cfg_predicates() -> Result<(), String> {
    let dir = TempDir::new("cond-pub-use-cfg")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Conditional `pub use` under `feature = "x"` must NOT credit `cfg(not(feature = "x"))` impl.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "mod inner { pub trait ClockPort {} }\n#[cfg(feature = \"x\")]\npub use inner::ClockPort;\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\n#[cfg(not(feature = \"x\"))]\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let contra_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected contradictory cfg on conditional pub use to fail".to_owned())?;
    assert!(contra_err.contains("demo-rt::ClockPort"), "unexpected error: {contra_err}");

    // Matching `cfg(feature = "x")` credits parity.
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\n#[cfg(feature = \"x\")]\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Conditional explicit shadowing only blocks the shadowed branch, preserving the glob branch.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub mod v2 { pub trait ClockPort {} }\n",
            "pub use v2::*;\n",
            "#[cfg(feature = \"alt\")]\n",
            "pub use std::cmp::Eq as ClockPort;\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "#[derive(PartialEq)]\nstruct Sim;\n#[cfg(feature = \"alt\")]\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let shadow_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected shadowed alt branch not to credit parity".to_owned())?;
    assert!(shadow_err.contains("demo-rt::ClockPort"), "unexpected error: {shadow_err}");

    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\n#[cfg(not(feature = \"alt\"))]\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    // Private `use` does not leak into public crate exports.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "mod inner { pub trait ClockPort {} }\nuse inner::ClockPort;\n",
    )?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let priv_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected private use not to satisfy external port parity".to_owned())?;
    assert!(priv_err.contains("demo-rt::ClockPort"), "unexpected error: {priv_err}");

    Ok(())
}

#[test]
fn cargo_lib_and_bin_targets_maintain_isolated_export_graphs() -> Result<(), String> {
    let dir = TempDir::new("lib-bin-export-isolation")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    let manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Bin target `pub use v2::ClockPort;` must NOT make `demo_rt::ClockPort` appear exported
    // from the library target when `src/lib.rs` does not reexport it.
    dir.write("crates/demo-rt/src/v2.rs", "pub trait ClockPort {}\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub mod v2;\n")?;
    dir.write("crates/demo-rt/src/main.rs", "mod v2;\npub use v2::ClockPort;\nfn main() {}\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct Sim;\nimpl demo_rt::ClockPort for Sim {}\n",
    )?;
    let bin_leak_err = super::check_port_parity_with(&dir.path, &manifest)
        .err()
        .ok_or_else(|| "expected bin target pub use not to pollute lib export graph".to_owned())?;
    assert!(bin_leak_err.contains("demo-rt::ClockPort"), "unexpected error: {bin_leak_err}");

    // Conversely, bin target shadowing `pub use std::cmp::Eq as ClockPort;` must NOT erase
    // the library target's genuine `pub use v2::ClockPort;`.
    dir.write("crates/demo-rt/src/lib.rs", "pub mod v2;\npub use v2::ClockPort;\n")?;
    dir.write("crates/demo-rt/src/main.rs", "pub use std::cmp::Eq as ClockPort;\nfn main() {}\n")?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    Ok(())
}

#[test]
fn verus_item_macros_reject_hidden_pub_trait_mod_or_include() -> Result<(), String> {
    let dir = TempDir::new("verus-item-macro-guard")?;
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

    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\nverin::verus! { fn helper() -> u8 { 1 } }\n",
    )?;
    assert_eq!(super::check_port_parity_with(&dir.path, &manifest), Ok(()));

    for (label, body) in [
        ("pub trait inside verus!", "pub trait Hidden {}"),
        ("mod inside verus!", "mod hidden {}"),
        ("include! inside verus!", "include!(\"hidden.inc\");"),
    ] {
        dir.write(
            "crates/demo-rt/src/lib.rs",
            &format!("pub trait ClockPort {{}}\nverin::verus! {{ {body} }}\n"),
        )?;
        let err = super::check_port_parity_with(&dir.path, &manifest)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail closed"))?;
        assert!(
            err.contains("unsupported `verus!` block"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn port_parity_covers_catalog_macros_cycles_bin_targets_and_error_paths() -> Result<(), String> {
    use super::super::port_parity::{PortTraitCatalog, insert_cfg_path_entry};

    // 1. Top-level `check_port_parity` fails fast on empty tempdir.
    let empty = TempDir::new("port-parity-empty")?;
    assert!(check_port_parity(&empty.path).is_err());

    // 2. Duplicate manifest entry, DomainTrait-only manifest (empty expected_ports),
    //    and missing symbiote-sim/src directory.
    let dir = TempDir::new("port-parity-misc")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait PureDomain {}\n")?;
    let domain_only = [PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "PureDomain",
        kind: PublicTraitKind::DomainTrait,
    }];
    assert_eq!(check_port_parity_with(&dir.path, &domain_only), Ok(()));

    let dup_manifest = [domain_only[0], domain_only[0]];
    assert!(check_port_parity_with(&dir.path, &dup_manifest).is_err());

    let port_manifest = [PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "PureDomain",
        kind: PublicTraitKind::Port,
    }];
    assert!(check_port_parity_with(&dir.path, &port_manifest).is_err());

    // 3. `insert_cfg_path_entry` with unsat cfg, `PortTraitCatalog::match_resolved_trait`
    //    (public miss, internal hit, internal miss), and `build_port_trait_catalog` edges.
    let mut cat = PortTraitCatalog::default();
    insert_cfg_path_entry(
        &mut cat.public_paths,
        vec!["a".to_owned()],
        ("a".to_owned(), "T".to_owned()),
        CfgExpr::False,
    );
    assert!(cat.public_paths.is_empty());
    insert_cfg_path_entry(
        &mut cat.internal_paths,
        vec!["demo_rt".to_owned(), "ClockPort".to_owned()],
        ("demo_rt".to_owned(), "ClockPort".to_owned()),
        CfgExpr::True,
    );
    assert!(
        cat.match_resolved_trait(
            "demo_rt",
            &["demo_rt".to_owned(), "ClockPort".to_owned()],
            &CfgExpr::True
        )
        .is_some()
    );
    assert!(
        cat.match_resolved_trait(
            "other",
            &["demo_rt".to_owned(), "ClockPort".to_owned()],
            &CfgExpr::True
        )
        .is_none()
    );
    assert!(
        cat.match_resolved_trait(
            "demo_rt",
            &["demo_rt".to_owned(), "Missing".to_owned()],
            &CfgExpr::True
        )
        .is_none()
    );
    assert!(
        cat.match_resolved_trait(
            "demo_rt",
            &["demo_rt".to_owned(), "ClockPort".to_owned()],
            &CfgExpr::False
        )
        .is_none()
    );

    Ok(())
}

#[test]
fn port_parity_covers_bin_targets_and_trait_catalog_merging() -> Result<(), String> {
    use super::super::port_parity::build_port_trait_catalog;

    // `build_port_trait_catalog` with DomainTrait entry, unrequested trait, and bin-only trait.
    let bin_dir = TempDir::new("port-parity-bin-cat")?;
    bin_dir.write(
        "crates/demo-bin/Cargo.toml",
        "[package]\nname = \"demo-bin\"\n[[bin]]\nname = \"demo-bin\"\npath = \"src/main.rs\"\n",
    )?;
    bin_dir.write("crates/demo-bin/src/v.rs", "pub trait BinPort {}\npub trait Extra {}\n")?;
    bin_dir.write("crates/demo-bin/src/main.rs", "mod v;\nfn main() {}\n")?;
    bin_dir.write("crates/demo-bin/src/lib.rs", "pub mod v;\n")?;
    let cat_built = build_port_trait_catalog(
        &[("demo-bin".to_owned(), bin_dir.path.join("crates/demo-bin"))],
        &[
            PublicTraitManifestEntry {
                crate_name: "demo-bin",
                trait_name: "BinPort",
                kind: PublicTraitKind::Port,
            },
            PublicTraitManifestEntry {
                crate_name: "demo-bin",
                trait_name: "Extra",
                kind: PublicTraitKind::DomainTrait,
            },
        ],
    )?;
    assert!(!cat_built.public_paths.is_empty());

    // Explicit `[[bin]]` before auto `lib` hits Bin -> Lib upgrade merge in discover_workspace_pub_traits.
    bin_dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    bin_dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "struct S;\nimpl S {}\nimpl demo_bin::v::BinPort for S {}\n",
    )?;
    assert_eq!(
        check_port_parity_with(
            &bin_dir.path,
            &[
                PublicTraitManifestEntry {
                    crate_name: "demo-bin",
                    trait_name: "BinPort",
                    kind: PublicTraitKind::Port,
                },
                PublicTraitManifestEntry {
                    crate_name: "demo-bin",
                    trait_name: "Extra",
                    kind: PublicTraitKind::DomainTrait,
                },
            ]
        ),
        Ok(())
    );

    // Bin-only port trait (no lib.rs) fails parity cleanly (build_expected_port_paths skips non-lib).
    let bin_only = TempDir::new("port-parity-bin-only")?;
    bin_only.write("crates/demo-bin/Cargo.toml", "[package]\nname = \"demo-bin\"\n")?;
    bin_only.write("crates/demo-bin/src/main.rs", "pub trait OnlyBin {}\nfn main() {}\n")?;
    bin_only.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    bin_only.write("crates/symbiote-sim/src/lib.rs", "pub struct S;\n")?;
    assert!(
        check_port_parity_with(
            &bin_only.path,
            &[PublicTraitManifestEntry {
                crate_name: "demo-bin",
                trait_name: "OnlyBin",
                kind: PublicTraitKind::Port,
            }]
        )
        .is_err()
    );

    Ok(())
}

#[test]
fn port_parity_covers_macro_safety_cycles_verus_and_io_errors() -> Result<(), String> {
    // Macro safety, compile_error!, verus! nested group, macro_use merging, and include cycles.
    let mac = TempDir::new("port-parity-macros")?;
    mac.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    mac.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    mac.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "struct S;\n",
            "impl demo_rt::ClockPort for S {}\n",
            "#[cfg(feature = \"only_a\")] mod gated_inline { pub struct G; }\n",
            "#[cfg(feature = \"only_a\")] mod gated_ext;\n",
            "include!(\"cyc.inc\");\n",
            "include!(\"unsat.inc\");\n",
        ),
    )?;
    mac.write("crates/symbiote-sim/src/gated_ext.rs", "pub struct GE;\n")?;
    mac.write("crates/symbiote-sim/src/cyc.inc", "include!(\"cyc.inc\");\n")?;
    mac.write("crates/symbiote-sim/src/unsat.inc", "#![cfg(any())]\npub struct U;\n")?;

    mac.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "compile_error!(\"allowed\");\n",
            "verin::verus! { pub struct Ok; fn x() { let include = 1; let _ = include; } }\n",
            "macro_rules! safe_ty { ($t:ty) => { const _: $crate::Ok = $crate::Ok; }; }\n",
            "safe_ty!(u8);\n",
            "macro_rules! outer_kept { () => {}; }\n",
            "#[macro_use]\n",
            "mod m_override {\n",
            "    macro_rules! safe_ty { ($t:ty) => { const _: () = (); }; }\n",
            "}\n",
            "#[cfg_attr(any(), macro_use)]\n",
            "#[cfg_attr(all(), bad = ,)]\n",
            "mod m_unsat { macro_rules! hidden { () => {}; } }\n",
            "include!(\"self_cyc.inc\");\n",
        ),
    )?;
    mac.write("crates/demo-rt/src/self_cyc.inc", "include!(\"self_cyc.inc\");\n")?;
    let clock_manifest = [PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: PublicTraitKind::Port,
    }];
    assert_eq!(check_port_parity_with(&mac.path, &clock_manifest), Ok(()));

    // Unsafe macro patterns: nested macro call, unbound $var, unsafe metavar kind,
    // empty macro_rules!, nested verus! group containing pub trait, qualified macro call.
    for bad_lib in [
        "pub trait ClockPort {}\nmacro_rules! nested { () => { other!(); }; }\nnested!();\n",
        "pub trait ClockPort {}\nmacro_rules! unbound { () => { $x }; }\nunbound!();\n",
        "pub trait ClockPort {}\nmacro_rules! ident_arg { ($x:ident) => { struct $x; }; }\nident_arg!(A);\n",
        "pub trait ClockPort {}\nmacro_rules! empty_mac {}\nempty_mac!();\n",
        "pub trait ClockPort {}\nverin::verus! { { pub trait Nested {} } }\n",
        "pub trait ClockPort {}\nfoo::bar!();\n",
        "pub trait ClockPort {}\n::bar!();\n",
        "pub trait ClockPort {}\nstruct Broken(\n",
    ] {
        mac.write("crates/demo-rt/src/lib.rs", bad_lib)?;
        assert!(
            check_port_parity_with(&mac.path, &clock_manifest).is_err(),
            "expected failure for `{bad_lib}`"
        );
    }

    // Invalid UTF-8 in demo-rt and sim files fail closed.
    mac.write_bytes("crates/demo-rt/src/lib.rs", &[0xff])?;
    assert!(check_port_parity_with(&mac.path, &clock_manifest).is_err());

    mac.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
    mac.write("crates/symbiote-sim/src/lib.rs", "struct Broken(\n")?;
    assert!(check_port_parity_with(&mac.path, &clock_manifest).is_err());
    mac.write_bytes("crates/symbiote-sim/src/lib.rs", &[0xff])?;
    assert!(check_port_parity_with(&mac.path, &clock_manifest).is_err());

    mac.write("crates/symbiote-sim/src/lib.rs", "include!(\"bad.inc\");\n")?;
    mac.write("crates/symbiote-sim/src/bad.inc", "struct Broken(\n")?;
    assert!(check_port_parity_with(&mac.path, &clock_manifest).is_err());
    mac.write_bytes("crates/symbiote-sim/src/bad.inc", &[0xff])?;
    assert!(check_port_parity_with(&mac.path, &clock_manifest).is_err());

    Ok(())
}

#[test]
fn port_parity_covers_duplicate_traits_macro_edges_and_sim_error_propagation() -> Result<(), String>
{
    use crate::verify_checks::cfg_resolver::CfgExpr;

    let clock_manifest = [PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: PublicTraitKind::Port,
    }];

    // 1. Malformed Cargo.toml in crates/ fails discover_package_dirs (L171).
    let bad_toml = TempDir::new("port-parity-bad-toml")?;
    bad_toml.write("crates/bad/Cargo.toml", "bad = = =")?;
    assert!(check_port_parity_with(&bad_toml.path, &clock_manifest).is_err());

    // 2. Duplicate pub trait across two files (L185 F) and same file via two #[path] mods (L187 F).
    let dup = TempDir::new("port-parity-dup")?;
    dup.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dup.write("crates/demo-rt/src/lib.rs", "pub mod a; pub mod b;\n")?;
    dup.write("crates/demo-rt/src/a.rs", "pub trait ClockPort {}\n")?;
    dup.write("crates/demo-rt/src/b.rs", "pub trait ClockPort {}\n")?;
    assert!(check_port_parity_with(&dup.path, &clock_manifest).is_err());

    dup.write(
        "crates/demo-rt/src/lib.rs",
        "#[path = \"a.rs\"] pub mod m1;\n#[path = \"a.rs\"] pub mod m2;\n",
    )?;
    assert!(check_port_parity_with(&dup.path, &clock_manifest).is_err());

    // 3. Disjoint-cfg internal trait lookup (L329 F), `build_port_trait_catalog` export-depth errors (L403, L410) & manifest error (L678).
    let cat_dir = TempDir::new("port-parity-cat")?;
    cat_dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    cat_dir
        .write("crates/demo-rt/src/lib.rs", "#[cfg(feature = \"a\")] pub trait ClockPort {}\n")?;
    let catalog = super::super::port_parity::build_port_trait_catalog(
        &[("demo-rt".to_owned(), cat_dir.path.join("crates/demo-rt"))],
        &clock_manifest,
    )?;
    let not_a = CfgExpr::Atom("feature=\"a\"".to_owned()).negate();
    assert!(
        catalog
            .match_resolved_trait(
                "demo_rt",
                &["demo_rt".to_owned(), "ClockPort".to_owned()],
                &not_a
            )
            .is_none()
    );

    cat_dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort {}\npub mod a { pub use super as b; }\n",
    )?;
    assert!(
        super::super::port_parity::build_port_trait_catalog(
            &[("demo-rt".to_owned(), cat_dir.path.join("crates/demo-rt"))],
            &clock_manifest,
        )
        .is_err()
    );

    let bin_cat = TempDir::new("port-parity-bin-cat")?;
    bin_cat.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    bin_cat.write(
        "crates/demo-rt/src/main.rs",
        "pub trait ClockPort {}\nmod a { use super as b; }\n",
    )?;
    assert!(
        super::super::port_parity::build_port_trait_catalog(
            &[("demo-rt".to_owned(), bin_cat.path.join("crates/demo-rt"))],
            &clock_manifest,
        )
        .is_err()
    );
    bin_cat.write("crates/demo-rt/Cargo.toml", "bad = = =")?;
    assert!(
        super::super::port_parity::build_port_trait_catalog(
            &[("demo-rt".to_owned(), bin_cat.path.join("crates/demo-rt"))],
            &clock_manifest,
        )
        .is_err()
    );

    Ok(())
}

#[test]
fn port_parity_covers_trait_discovery_macro_use_and_bad_path_edges() -> Result<(), String> {
    let clock_manifest = [PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: PublicTraitKind::Port,
    }];

    // Trait discovery macro_use / cfg_attr / bad #[path] / unnamed macro_rules!() edges.
    let disc = TempDir::new("port-parity-disc")?;
    disc.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    disc.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::ClockPort for () {}\n")?;
    disc.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "#[cfg_attr] mod m_no_list {}\n",
            "#[cfg(feature = \"a\")] macro_rules! m_drop { () => {}; }\n",
            "#[cfg_attr(feature = \"a\", macro_use)]\n",
            "mod m_drop_same { macro_rules! m_drop { () => {}; } }\n",
            "#[cfg_attr(not(feature = \"a\"), macro_use)]\n",
            "mod m_disjoint { #[cfg(feature = \"a\")] macro_rules! m_disjoint_only { () => {}; } }\n",
            "macro_rules! m_uncond { () => {}; }\n",
            "#[macro_use] mod m_uncond_mod { macro_rules! m_uncond { () => {}; } }\n",
            "macro_rules!();\n",
        ),
    )?;
    assert_eq!(check_port_parity_with(&disc.path, &clock_manifest), Ok(()));

    for bad_rt in [
        "pub trait ClockPort {}\n#[path = 123] mod inner {}\n",
        "pub trait ClockPort {}\n#[path = 123] mod sub;\n",
        "pub trait ClockPort {}\nmod sub;\n",
    ] {
        disc.write("crates/demo-rt/src/lib.rs", bad_rt)?;
        disc.write("crates/demo-rt/src/sub.rs", "struct Broken(\n")?;
        assert!(
            check_port_parity_with(&disc.path, &clock_manifest).is_err(),
            "expected err for `{bad_rt}`"
        );
    }

    Ok(())
}

#[test]
fn port_parity_covers_sim_include_cycle_indeterminate_cfg_and_error_paths() -> Result<(), String> {
    use std::fmt::Write as _;

    let clock_manifest = [PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: PublicTraitKind::Port,
    }];

    // Omit `crates/symbiote-sim/Cargo.toml` so trait discovery skips sim while `collect_sim_implemented_ports` scans it.
    let sim = TempDir::new("port-parity-sim-edges")?;
    sim.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    sim.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;

    // Indeterminate cfg (exhausts DPLL 256-step budget: possibly sat, not definitely sat) for inline/out-of-line mod & included file.
    let indet_cfg = concat!(
        "all(",
        "any(a0, b0), any(a1, b1), any(a2, b2), any(a3, b3), ",
        "any(a4, b4), any(a5, b5), any(a6, b6), any(a7, b7), ",
        "any(c, d), any(c, not(d)), any(not(c), d), any(not(c), not(d))",
        ")"
    );
    let mut ok_sim = String::from("impl demo_rt::ClockPort for () {}\n");
    ok_sim.push_str("#[path = \"lib.rs\"] mod self_cyc;\n");
    ok_sim.push_str("macro_rules! noop { () => {}; }\nnoop!();\n");
    ok_sim.push_str("include!(\"unsat.inc\");\n");
    ok_sim.push_str("include!(\"indet.inc\");\n");
    let _ = writeln!(ok_sim, "#[cfg_attr({indet_cfg}, path = \"alt\")] mod indet_inline {{}}");
    let _ = writeln!(ok_sim, "#[cfg_attr({indet_cfg}, path = \"alt.rs\")] mod indet_out;");
    sim.write("crates/symbiote-sim/src/lib.rs", &ok_sim)?;
    sim.write("crates/symbiote-sim/src/alt.rs", "pub struct Alt;\n")?;
    sim.write("crates/symbiote-sim/src/indet_out.rs", "pub struct DefOut;\n")?;
    sim.write(
        "crates/symbiote-sim/src/unsat.inc",
        "#![cfg(all(feature = \"a\", not(feature = \"a\")))]\npub struct Unsat;\n",
    )?;
    sim.write(
        "crates/symbiote-sim/src/indet.inc",
        &format!("#![cfg({indet_cfg})]\npub struct Indet;\n"),
    )?;
    assert_eq!(check_port_parity_with(&sim.path, &clock_manifest), Ok(()));

    // Error propagation in `collect_sim_impls_*`.
    let mut chain = String::new();
    for i in 0..260 {
        let _ = writeln!(chain, "use a{} as a{i};", i + 1);
    }
    sim.write("crates/symbiote-sim/src/bad_mod.inc", "#[path = 123] mod bad;\n")?;
    sim.write("crates/symbiote-sim/src/sub.rs", "struct Broken(\n")?;
    for bad_sim in [
        chain.clone(),
        "include!(\"missing.inc\");\n".to_owned(),
        "include!(\"bad_mod.inc\");\n".to_owned(),
        "#[path = 123] mod inner {}\n".to_owned(),
        format!("mod inner {{ {chain} }}\n"),
        "mod inner { include!(\"missing.inc\"); }\n".to_owned(),
        "mod inner { #[path = 123] mod nested; }\n".to_owned(),
        "#[path = 123] mod sub;\n".to_owned(),
        "mod sub;\n".to_owned(),
    ] {
        sim.write("crates/symbiote-sim/src/lib.rs", &bad_sim)?;
        assert!(
            check_port_parity_with(&sim.path, &clock_manifest).is_err(),
            "expected err for `{bad_sim}`"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let locked_sim = TempDir::new("port-parity-sim-locked-bin")?;
        locked_sim.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        locked_sim.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        locked_sim
            .write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::ClockPort for () {}\n")?;
        let bdir = locked_sim.path.join("crates/symbiote-sim/src/bin");
        fs::create_dir_all(&bdir).map_err(|e| e.to_string())?;
        fs::set_permissions(&bdir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let res = check_port_parity_with(&locked_sim.path, &clock_manifest);
        fs::set_permissions(&bdir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}
