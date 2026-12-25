use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    PortTraitCatalog, PublicTraitKind, PublicTraitManifestEntry, build_port_trait_catalog,
    check_port_parity, check_port_parity_with, insert_cfg_path_entry,
};
use crate::verify_checks::cfg_resolver::CfgExpr;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, TestCaseError> {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-pparity-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(TestCaseError::fail(format!(
                        "failed to create temp dir `{}`: {err}",
                        path.display()
                    )));
                }
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| TestCaseError::fail(err.to_string()))?;
        }
        fs::write(&target, content).map_err(|err| TestCaseError::fail(err.to_string()))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

const CLOCK_MANIFEST: &[PublicTraitManifestEntry] = &[PublicTraitManifestEntry {
    crate_name: "demo-rt",
    trait_name: "ClockPort",
    kind: PublicTraitKind::Port,
}];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn manifest_completeness_and_sim_parity_enforce_exact_classification_and_impls(
        alias in "[A-Z][a-z]{2,6}Alias",
    ) {
        // Top-level `check_port_parity` fails on empty dir.
        let empty = PropTempDir::new("empty")?;
        let top_err = check_port_parity(&empty.path);
        prop_assert!(top_err.is_err());

        let dir = PropTempDir::new("manifest")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "pub trait ClockPort {}\n",
                "pub trait PureDomain {}\n",
                "#[cfg(test)] pub trait TestOnlyTrait {}\n",
                "mod test_only;\n",
            ),
        )?;
        dir.write("crates/demo-rt/src/test_only.rs", "#![cfg(test)]\npub trait InnerCfgTrait {}\n")?;
        dir.write("crates/demo-rt/src/orphan.rs", "pub trait OrphanTrait {}\n")?;

        // DomainTrait-only manifest passes even without symbiote-sim.
        dir.write("crates/demo-rt/src/lib.rs", "pub trait PureDomain {}\n")?;
        let domain_only = [PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "PureDomain",
            kind: PublicTraitKind::DomainTrait,
        }];
        let dom_ok = check_port_parity_with(&dir.path, &domain_only);
        prop_assert_eq!(dom_ok, Ok(()));

        // Duplicate manifest entry fails.
        let dup_manifest = [domain_only[0], domain_only[0]];
        let dup_err = check_port_parity_with(&dir.path, &dup_manifest);
        prop_assert!(dup_err.is_err());

        // Missing symbiote-sim/src fails when a Port exists.
        let missing_sim = check_port_parity_with(
            &dir.path,
            &[PublicTraitManifestEntry {
                crate_name: "demo-rt",
                trait_name: "PureDomain",
                kind: PublicTraitKind::Port,
            }],
        );
        prop_assert!(missing_sim.is_err());

        // Valid Port + DomainTrait with aliased, path-qualified, out-of-line super, and included sim impls.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub trait PureDomain {}\ntrait PrivateHelper {}\nmod test_only;\n",
        )?;
        dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            &format!(
                "use demo_rt::ClockPort as {alias};\nmod child;\n#[cfg(test)] include!(\"t.inc\");\nmod inner_test;\n"
            ),
        )?;
        dir.write(
            "crates/symbiote-sim/src/child.rs",
            &format!("use super::{alias};\nstruct Sim;\nimpl {alias} for Sim {{}}\n"),
        )?;
        dir.write("crates/symbiote-sim/src/t.inc", "impl demo_rt::ClockPort for () {}\n")?;
        dir.write(
            "crates/symbiote-sim/src/inner_test.rs",
            "#![cfg(test)]\nimpl demo_rt::ClockPort for () {}\n",
        )?;
        let valid_manifest = [
            CLOCK_MANIFEST[0],
            PublicTraitManifestEntry {
                crate_name: "demo-rt",
                trait_name: "PureDomain",
                kind: PublicTraitKind::DomainTrait,
            },
        ];
        let valid_ok = check_port_parity_with(&dir.path, &valid_manifest);
        prop_assert_eq!(valid_ok, Ok(()));

        // Unclassified pub trait (direct, included, concat-included, cfg_attr path) fails.
        dir.write("crates/demo-rt/src/extra1xtrue.inc", "pub trait Sneaky {}\n")?;
        for bad_rt in [
            "pub trait ClockPort {}\npub trait PureDomain {}\npub trait Sneaky {}\n",
            "pub trait ClockPort {}\npub trait PureDomain {}\ninclude!(concat!(\"extra\", 1, 'x', true, \".inc\"));\n",
            "pub trait ClockPort {}\npub trait PureDomain {}\n#[cfg_attr(feature = \"alt\", path = \"extra1xtrue.inc\")] mod sub;\n",
        ] {
            dir.write("crates/demo-rt/src/sub.rs", "pub struct Ok;\n")?;
            dir.write("crates/demo-rt/src/lib.rs", bad_rt)?;
            let err = check_port_parity_with(&dir.path, &valid_manifest);
            let has_sneaky = err.as_ref().is_err_and(|m| m.contains("Sneaky"));
            prop_assert!(has_sneaky);
        }

        // Stale manifest entry fails.
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        let stale = check_port_parity_with(&dir.path, &valid_manifest);
        let is_stale = stale.as_ref().is_err_and(|m| m.contains("stale"));
        prop_assert!(is_stale);

        // Missing or cfg-contradicted sim impl fails.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "mod inner { pub trait ClockPort {} }\n#[cfg(feature = \"x\")] pub use inner::ClockPort;\n",
        )?;
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "#[cfg(not(feature = \"x\"))] impl demo_rt::ClockPort for () {}\n",
        )?;
        let contra = check_port_parity_with(&dir.path, CLOCK_MANIFEST);
        prop_assert!(contra.is_err());

        // Matching cfg credits parity.
        dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "#[cfg(feature = \"x\")] impl demo_rt::ClockPort for () {}\n",
        )?;
        let matched_ok = check_port_parity_with(&dir.path, CLOCK_MANIFEST);
        prop_assert_eq!(matched_ok, Ok(()));
    }

    #[test]
    fn port_trait_catalog_and_bin_lib_target_isolation_preserve_identity(
        crate_suffix in "[a-z]{2,5}",
    ) {
        let mut cat = PortTraitCatalog::default();
        let pkg_ident = format!("demo_{crate_suffix}");
        insert_cfg_path_entry(
            &mut cat.public_paths,
            vec![pkg_ident.clone(), "ClockPort".to_owned()],
            (pkg_ident.clone(), "ClockPort".to_owned()),
            CfgExpr::False,
        );
        prop_assert!(cat.public_paths.is_empty());

        let feat_a = CfgExpr::Atom("feature=\"a\"".to_owned());
        insert_cfg_path_entry(
            &mut cat.internal_paths,
            vec![pkg_ident.clone(), "ClockPort".to_owned()],
            (pkg_ident.clone(), "ClockPort".to_owned()),
            feat_a.clone(),
        );
        insert_cfg_path_entry(
            &mut cat.internal_paths,
            vec![pkg_ident.clone(), "ClockPort".to_owned()],
            (pkg_ident.clone(), "ClockPort".to_owned()),
            feat_a.clone(),
        );
        let hit = cat.match_resolved_trait(
            &pkg_ident,
            &[pkg_ident.clone(), "ClockPort".to_owned()],
            &feat_a,
        );
        prop_assert!(hit.is_some());
        let miss_crate = cat.match_resolved_trait(
            "other_crate",
            &[pkg_ident.clone(), "ClockPort".to_owned()],
            &feat_a,
        );
        prop_assert!(miss_crate.is_none());
        let miss_name = cat.match_resolved_trait(
            &pkg_ident,
            &[pkg_ident.clone(), "Missing".to_owned()],
            &feat_a,
        );
        prop_assert!(miss_name.is_none());
        let miss_cfg = cat.match_resolved_trait(
            &pkg_ident,
            &[pkg_ident.clone(), "ClockPort".to_owned()],
            &feat_a.negate(),
        );
        prop_assert!(miss_cfg.is_none());

        // Bin + Lib target merging, reexports, and bin-only rejection.
        let bin_dir = PropTempDir::new("bin-cat")?;
        bin_dir.write(
            "crates/demo-bin/Cargo.toml",
            "[package]\nname = \"demo-bin\"\n[[bin]]\nname = \"demo-bin\"\npath = \"src/main.rs\"\n",
        )?;
        bin_dir.write("crates/demo-bin/src/v.rs", "pub trait BinPort {}\npub trait Extra {}\n")?;
        bin_dir.write("crates/demo-bin/src/main.rs", "mod v;\npub use v::BinPort;\nfn main() {}\n")?;
        bin_dir.write("crates/demo-bin/src/lib.rs", "pub mod v;\npub use v::BinPort;\n")?;
        bin_dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        bin_dir.write(
            "crates/symbiote-sim/src/lib.rs",
            "struct S;\nimpl S {}\nimpl demo_bin::BinPort for S {}\n",
        )?;

        let bin_manifest = [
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
        ];
        let cat_built = build_port_trait_catalog(
            &[("demo-bin".to_owned(), bin_dir.path.join("crates/demo-bin"))],
            &bin_manifest,
        )
        .map_err(TestCaseError::fail)?;
        let pub_hit = cat_built.match_resolved_trait(
            "other",
            &["demo_bin".to_owned(), "BinPort".to_owned()],
            &CfgExpr::True,
        );
        prop_assert!(pub_hit.is_some());
        let pub_miss = cat_built.match_resolved_trait(
            "other",
            &["demo_bin".to_owned(), "BinPort".to_owned()],
            &CfgExpr::False,
        );
        prop_assert!(pub_miss.is_none());

        let bin_parity_ok = check_port_parity_with(&bin_dir.path, &bin_manifest);
        prop_assert_eq!(bin_parity_ok, Ok(()));

        // Lib-first default target order (lib.rs then main.rs) merges Bin into existing Lib entry.
        bin_dir.write("crates/demo-bin/Cargo.toml", "[package]\nname = \"demo-bin\"\n")?;
        let lib_first_ok = check_port_parity_with(&bin_dir.path, &bin_manifest);
        prop_assert_eq!(lib_first_ok, Ok(()));

        // Bin-only trait fails parity cleanly.
        let bin_only = PropTempDir::new("bin-only")?;
        bin_only.write("crates/demo-bin/Cargo.toml", "[package]\nname = \"demo-bin\"\n")?;
        bin_only.write("crates/demo-bin/src/main.rs", "pub trait OnlyBin {}\nfn main() {}\n")?;
        bin_only.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
        bin_only.write("crates/symbiote-sim/src/lib.rs", "pub struct S;\n")?;
        let bin_only_err = check_port_parity_with(
            &bin_only.path,
            &[PublicTraitManifestEntry {
                crate_name: "demo-bin",
                trait_name: "OnlyBin",
                kind: PublicTraitKind::Port,
            }],
        );
        prop_assert!(bin_only_err.is_err());

        // `build_port_trait_catalog` export depth errors (lib and bin) & invalid Cargo.toml.
        let cat_err = PropTempDir::new("cat-err")?;
        cat_err.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        cat_err.write(
            "crates/demo-rt/src/lib.rs",
            "pub trait ClockPort {}\npub mod a { pub use super as b; }\n",
        )?;
        let lib_depth_err = build_port_trait_catalog(
            &[("demo-rt".to_owned(), cat_err.path.join("crates/demo-rt"))],
            CLOCK_MANIFEST,
        );
        prop_assert!(lib_depth_err.is_err());

        cat_err.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::ClockPort for () {}\n")?;
        let parity_depth_err = check_port_parity_with(&cat_err.path, CLOCK_MANIFEST);
        prop_assert!(parity_depth_err.is_err());

        let bin_err = PropTempDir::new("bin-cat-err")?;
        bin_err.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        bin_err.write(
            "crates/demo-rt/src/main.rs",
            "pub trait ClockPort {}\nmod a { use super as b; }\n",
        )?;
        let bin_depth_err = build_port_trait_catalog(
            &[("demo-rt".to_owned(), bin_err.path.join("crates/demo-rt"))],
            CLOCK_MANIFEST,
        );
        prop_assert!(bin_depth_err.is_err());

        bin_err.write("crates/demo-rt/Cargo.toml", "bad = = =")?;
        let toml_err = build_port_trait_catalog(
            &[("demo-rt".to_owned(), bin_err.path.join("crates/demo-rt"))],
            CLOCK_MANIFEST,
        );
        prop_assert!(toml_err.is_err());
    }

    #[test]
    fn macro_safety_verus_duplicate_traits_and_sim_cfg_fail_closed(
        feat in "[a-z]{2,5}",
    ) {
        // Duplicate pub traits across modules/files/paths fail closed.
        let dup = PropTempDir::new("dup")?;
        dup.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dup.write("crates/demo-rt/src/a.rs", "pub trait ClockPort {}\n")?;
        dup.write("crates/demo-rt/src/b.rs", "pub trait ClockPort {}\n")?;
        for dup_lib in [
            "pub trait ClockPort {}\npub mod v2 { pub trait ClockPort {} }\n",
            "pub mod a;\npub mod b;\n",
            "#[path = \"a.rs\"] pub mod m1;\n#[path = \"a.rs\"] pub mod m2;\n",
        ] {
            dup.write("crates/demo-rt/src/lib.rs", dup_lib)?;
            let res = check_port_parity_with(&dup.path, CLOCK_MANIFEST);
            let is_dup = res.as_ref().is_err_and(|m| m.contains("ambiguous duplicate"));
            prop_assert!(is_dup);
        }

        // Safe macros, compile_error!, verus!, macro_use cfg scoping, include cycles, indeterminate cfg.
        let mac = PropTempDir::new("macros")?;
        mac.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        let indet_cfg = concat!(
            "all(",
            "any(a0, b0), any(a1, b1), any(a2, b2), any(a3, b3), ",
            "any(a4, b4), any(a5, b5), any(a6, b6), any(a7, b7), ",
            "any(c, d), any(c, not(d)), any(not(c), d), any(not(c), not(d))",
            ")"
        );
        let mut ok_sim = String::from(
            concat!(
                "impl demo_rt::ClockPort for () {}\n",
                "impl core::fmt::Debug for () {}\n",
                "#[path = \"lib.rs\"] mod self_cyc;\n",
                "macro_rules! noop { () => {}; }\nnoop!();\n",
                "#[cfg(feature = \"only_a\")] mod gated_inline { pub struct G; }\n",
                "#[cfg(feature = \"only_a\")] mod gated_ext;\n",
                "include!(\"cyc.inc\");\n",
                "include!(\"unsat.inc\");\n",
                "include!(\"indet.inc\");\n",
            ),
        );
        let _ = writeln!(ok_sim, "#[cfg_attr({indet_cfg}, path = \"alt\")] mod indet_in {{}}");
        let _ = writeln!(ok_sim, "#[cfg_attr({indet_cfg}, path = \"alt.rs\")] mod indet_out;");
        mac.write("crates/symbiote-sim/src/lib.rs", &ok_sim)?;
        mac.write("crates/symbiote-sim/src/gated_ext.rs", "pub struct GE;\n")?;
        mac.write("crates/symbiote-sim/src/alt.rs", "pub struct Alt;\n")?;
        mac.write("crates/symbiote-sim/src/indet_out.rs", "pub struct DefOut;\n")?;
        mac.write("crates/symbiote-sim/src/cyc.inc", "include!(\"cyc.inc\");\n")?;
        mac.write(
            "crates/symbiote-sim/src/unsat.inc",
            "#![cfg(all(feature = \"a\", not(feature = \"a\")))]\npub struct U;\n",
        )?;
        mac.write("crates/symbiote-sim/src/indet.inc", &format!("#![cfg({indet_cfg})]\npub struct I;\n"))?;

        mac.write(
            "crates/demo-rt/src/ext_helpers.rs",
            &format!("#![cfg_attr(feature = \"{feat}\", macro_use)]\nmacro_rules! ext_m {{ () => {{}}; }}\n"),
        )?;
        mac.write("crates/demo-rt/src/self_cyc.inc", "include!(\"self_cyc.inc\");\n")?;
        mac.write(
            "crates/demo-rt/src/lib.rs",
            &format!(
                concat!(
                    "pub trait ClockPort {{}}\n",
                    "compile_error!(\"allowed\");\n",
                    "verin::verus! {{ pub struct Ok; fn x() {{ let include = 1; let _ = include; }} }}\n",
                    "macro_rules! safe_ty {{ ($($t:ty),*) => {{ $(type _T = $t;)* const _: $crate::Ok = $crate::Ok; }}; }}\n",
                    "safe_ty!(u8);\n",
                    "macro_rules! partial_redef {{ () => {{}}; }}\n",
                    "#[cfg(feature = \"{feat}\")] macro_rules! partial_redef {{ () => {{}}; }}\n",
                    "#[cfg(feature = \"{feat}\")] macro_rules! disj_m {{ () => {{}}; }}\n",
                    "#[cfg(not(feature = \"{feat}\"))] macro_rules! disj_m {{ () => {{}}; }}\n",
                    "#[cfg(feature = \"{feat}\")] disj_m!();\n",
                    "macro_rules! outer_kept {{ () => {{}}; }}\n",
                    "#[macro_use] mod m_override {{ macro_rules! safe_ty {{ ($t:ty) => {{ const _: () = (); }}; }} }}\n",
                    "#[cfg_attr(any(), macro_use)] #[cfg_attr(all(), bad = ,)] #[cfg_attr] mod m_unsat {{ macro_rules! hidden {{ () => {{}}; }} }}\n",
                    "#[cfg(feature = \"{feat}\")] macro_rules! m_drop {{ () => {{}}; }}\n",
                    "#[cfg_attr(feature = \"{feat}\", macro_use)] mod m_drop_same {{ macro_rules! m_drop {{ () => {{}}; }} }}\n",
                    "#[cfg_attr(not(feature = \"{feat}\"), macro_use)] mod m_disjoint {{ #[cfg(feature = \"{feat}\")] macro_rules! m_disj {{ () => {{}}; }} }}\n",
                    "macro_rules! m_uncond {{ () => {{}}; }}\n",
                    "#[macro_use] mod m_uncond_mod {{ macro_rules! m_uncond {{ () => {{}}; }} }}\n",
                    "macro_rules!();\n",
                    "mod ext_helpers;\n",
                    "#[cfg(feature = \"{feat}\")] ext_m!();\n",
                    "include!(\"self_cyc.inc\");\n",
                ),
                feat = feat,
            ),
        )?;
        let safe_ok = check_port_parity_with(&mac.path, CLOCK_MANIFEST);
        prop_assert_eq!(safe_ok, Ok(()));

        // Unsafe macros, verus! hidden items, bad #[path], and parse/IO errors fail closed.
        mac.write("crates/demo-rt/src/sub.rs", "struct Broken(\n")?;
        for bad_rt in [
            "pub trait ClockPort {}\ninclude!(env!(\"OUT_DIR\"));\n".to_owned(),
            "pub trait ClockPort {}\nmacro_rules! mk { () => { pub trait H {} }; }\nmk!();\n".to_owned(),
            "pub trait ClockPort {}\nmacro_rules! grp { () => { (pub trait H {}) }; }\ngrp!();\n".to_owned(),
            "pub trait ClockPort {}\nunknown_unregistered_mac!();\n".to_owned(),
            "pub trait ClockPort {}\nmod inner { unknown_unregistered_mac!(); }\n".to_owned(),
            "pub trait ClockPort {}\ninclude!(\"sub.rs\");\n".to_owned(),
            "pub trait ClockPort {}\nmacro_rules! n { () => { other!(); }; }\nn!();\n".to_owned(),
            "pub trait ClockPort {}\nmacro_rules! u { () => { $x }; }\nu!();\n".to_owned(),
            "pub trait ClockPort {}\nmacro_rules! id { ($x:ident) => { struct $x; }; }\nid!(A);\n".to_owned(),
            "pub trait ClockPort {}\nmacro_rules! emp {}\nemp!();\n".to_owned(),
            "pub trait ClockPort {}\nverin::verus! { { pub trait Nested {} } }\n".to_owned(),
            "pub trait ClockPort {}\nverin::verus! { mod hidden {} }\n".to_owned(),
            "pub trait ClockPort {}\nverin::verus! { include!(\"h.inc\"); }\n".to_owned(),
            "pub trait ClockPort {}\nfoo::bar!();\n".to_owned(),
            "pub trait ClockPort {}\n::bar!();\n".to_owned(),
            "pub trait ClockPort {}\n#[path = 123] mod inner {}\n".to_owned(),
            "pub trait ClockPort {}\n#[path = 123] mod sub;\n".to_owned(),
            "pub trait ClockPort {}\nmod sub;\n".to_owned(),
            format!(
                "pub trait ClockPort {{}}\nmacro_rules! m {{ () => {{ pub trait H {{}} }}; }}\n#[cfg_attr(feature = \"{feat}\", macro_use)] mod h {{ macro_rules! m {{ () => {{}}; }} }}\n#[cfg(not(feature = \"{feat}\"))] m!();\n"
            ),
            format!(
                "pub trait ClockPort {{}}\n#[cfg_attr(feature = \"{feat}\", macro_use)] mod h {{ macro_rules! m {{ () => {{}}; }} }}\nm!();\n"
            ),
            "pub trait ClockPort {}\nstruct Broken(\n".to_owned(),
        ] {
            mac.write("crates/demo-rt/src/lib.rs", &bad_rt)?;
            let res = check_port_parity_with(&mac.path, CLOCK_MANIFEST);
            prop_assert!(res.is_err());
        }

        // Invalid UTF-8 in demo-rt and error propagation in symbiote-sim.
        mac.write_bytes("crates/demo-rt/src/lib.rs", &[0xff])?;
        let bad_rt_utf8 = check_port_parity_with(&mac.path, CLOCK_MANIFEST);
        prop_assert!(bad_rt_utf8.is_err());

        mac.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        let mut chain = String::new();
        for i in 0..260 {
            let _ = writeln!(chain, "use a{} as a{i};", i + 1);
        }
        let mut g4096 = String::new();
        for i in 0..4096 {
            let _ = writeln!(g4096, "use g{i}::*;");
        }
        mac.write("crates/symbiote-sim/src/bad_mod.inc", "#[path = 123] mod bad;\n")?;
        mac.write("crates/symbiote-sim/src/sub.rs", "struct Broken(\n")?;
        mac.write("crates/symbiote-sim/src/bad.inc", "struct Broken(\n")?;
        for bad_sim in [
            "struct Broken(\n".to_owned(),
            chain.clone(),
            format!("{g4096}impl ext::T for () {{}}\n"),
            "include!(\"missing.inc\");\n".to_owned(),
            "include!(\"bad.inc\");\n".to_owned(),
            "include!(\"bad_mod.inc\");\n".to_owned(),
            "#[path = 123] mod inner {}\n".to_owned(),
            format!("mod inner {{ {chain} }}\n"),
            "mod inner { include!(\"missing.inc\"); }\n".to_owned(),
            "mod inner { #[path = 123] mod nested; }\n".to_owned(),
            "#[path = 123] mod sub;\n".to_owned(),
            "mod sub;\n".to_owned(),
        ] {
            mac.write("crates/symbiote-sim/src/lib.rs", &bad_sim)?;
            let res = check_port_parity_with(&mac.path, CLOCK_MANIFEST);
            prop_assert!(res.is_err());
        }

        mac.write_bytes("crates/symbiote-sim/src/lib.rs", &[0xff])?;
        let bad_sim_utf8 = check_port_parity_with(&mac.path, CLOCK_MANIFEST);
        prop_assert!(bad_sim_utf8.is_err());

        mac.write("crates/symbiote-sim/src/lib.rs", "include!(\"bad.inc\");\n")?;
        mac.write_bytes("crates/symbiote-sim/src/bad.inc", &[0xff])?;
        let bad_inc_utf8 = check_port_parity_with(&mac.path, CLOCK_MANIFEST);
        prop_assert!(bad_inc_utf8.is_err());

        let bad_toml = PropTempDir::new("bad-toml")?;
        bad_toml.write("crates/bad/Cargo.toml", "bad = = =")?;
        let toml_res = check_port_parity_with(&bad_toml.path, CLOCK_MANIFEST);
        prop_assert!(toml_res.is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked = PropTempDir::new("locked-sim")?;
            locked.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
            locked.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
            locked.write("crates/symbiote-sim/src/lib.rs", "impl demo_rt::ClockPort for () {}\n")?;
            let bdir = locked.path.join("crates/symbiote-sim/src/bin");
            fs::create_dir_all(&bdir).map_err(|err| TestCaseError::fail(err.to_string()))?;
            fs::set_permissions(&bdir, fs::Permissions::from_mode(0o000))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let res = check_port_parity_with(&locked.path, CLOCK_MANIFEST);
            fs::set_permissions(&bdir, fs::Permissions::from_mode(0o755))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert!(res.is_err());
        }
    }
}
