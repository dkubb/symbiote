use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::super::{
    CompositionRootAllowance, ConcreteRealWorldPort, check_composition_root_isolation_with,
};
use super::{AssocCallKind, build_concrete_port_catalog, verify_concrete_port_definition_exists};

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
            let path = base.join(format!("symbiote-prop-cat-{label}-{pid}-{id}"));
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn associated_api_classification_resolves_derives_aliases_consts_and_std_traits(
        ctor_name in "make_[a-z]{2,6}",
        non_ctor_name in "read_[a-z]{2,6}",
    ) {
        let dir = PropTempDir::new("assoc-api")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write(
            "crates/demo-rt/src/lib.rs",
            "pub mod aliases { pub type Clock = u64; }\ninclude!(\"clock_decl.inc\");\n",
        )?;
        dir.write(
            "crates/demo-rt/src/clock_decl.inc",
            "pub mod clock;\npub use clock::SystemClock;\n",
        )?;
        dir.write(
            "crates/demo-rt/src/clock.rs",
            &format!(
                concat!(
                    "pub trait ClockPort {{ fn now(&self) -> u64; }}\n",
                    "#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]\n",
                    "pub struct SystemClock;\n",
                    "pub mod aliases {{\n",
                    "    pub type Clock = ::demo_rt::clock::SystemClock;\n",
                    "    pub type ClockRes = Result<Clock, ()>;\n",
                    "}}\n",
                    "use aliases::Clock as ImportedClock;\n",
                    "use aliases::*;\n",
                    "impl (SystemClock) {{\n",
                    "    pub const INST: Self = SystemClock;\n",
                    "    pub const VERSION: u64 = 1;\n",
                    "    pub fn new() -> Self {{ SystemClock }}\n",
                    "    pub fn {ctor_name}() -> ClockRes {{ Ok(SystemClock) }}\n",
                    "    pub fn via_use() -> ImportedClock {{ SystemClock }}\n",
                    "    pub fn via_glob() -> Clock {{ SystemClock }}\n",
                    "    pub fn via_crate() -> crate::clock::aliases::Clock {{ SystemClock }}\n",
                    "    pub fn via_super() -> super::clock::aliases::Clock {{ SystemClock }}\n",
                    "    pub fn via_pkg() -> demo_rt::clock::aliases::Clock {{ SystemClock }}\n",
                    "    pub fn via_abs() -> ::demo_rt::clock::aliases::Clock {{ SystemClock }}\n",
                    "    pub fn {non_ctor_name}() -> crate::aliases::Clock {{ 0 }}\n",
                    "}}\n",
                    "mod extra_impls {{\n",
                    "    impl super::SystemClock {{\n",
                    "        pub fn from_submod() -> super::SystemClock {{ super::SystemClock }}\n",
                    "    }}\n",
                    "}}\n",
                    "impl ClockPort for SystemClock {{ fn now(&self) -> u64 {{ 0 }} }}\n",
                ),
                ctor_name = ctor_name,
                non_ctor_name = non_ctor_name,
            ),
        )?;
        dir.write("crates/demo-core/Cargo.toml", "[package]\nname = \"demo-core\"\n")?;
        dir.write(
            "crates/demo-core/src/lib.rs",
            &format!(
                concat!(
                    "use core::cmp::{{Ord as StdOrd, PartialEq as StdPEq, PartialOrd as StdPOrd}};\n",
                    "use core::clone::Clone as StdClone;\n",
                    "use core::fmt::{{self, Debug as StdDebug}};\n",
                    "use core::hash::{{Hash as StdHash, Hasher}};\n",
                    "use core::ops::Drop as StdDrop;\n",
                    "use demo_rt::SystemClock;\n",
                    "pub fn ok(a: &SystemClock, b: &SystemClock, h: &mut impl Hasher, f: &mut fmt::Formatter<'_>) {{\n",
                    "    let _ = SystemClock::VERSION;\n",
                    "    let _ = SystemClock::{non_ctor_name}();\n",
                    "    let _ = <SystemClock as PartialEq>::eq(a, b);\n",
                    "    let _ = <SystemClock as StdPEq>::ne(a, b);\n",
                    "    let _ = <SystemClock as PartialOrd>::lt(a, b);\n",
                    "    let _ = <SystemClock as StdPOrd>::ge(a, b);\n",
                    "    let _ = <SystemClock as Ord>::cmp(a, b);\n",
                    "    let _ = <SystemClock as StdOrd>::max(*a, *b);\n",
                    "    let _ = <SystemClock as Clone>::clone(a);\n",
                    "    let _ = <SystemClock as StdClone>::clone(a);\n",
                    "    let _ = <SystemClock as StdHash>::hash(a, h);\n",
                    "    let _ = <SystemClock as StdDebug>::fmt(a, f);\n",
                    "    let _ = <SystemClock as Drop>::drop;\n",
                    "    let _ = <SystemClock as StdDrop>::drop;\n",
                    "    let _ = <SystemClock as demo_rt::clock::ClockPort>::now(a);\n",
                    "}}\n",
                ),
                non_ctor_name = non_ctor_name,
            ),
        )?;

        let concrete = [ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        }];

        let info = verify_concrete_port_definition_exists(&dir.path, concrete[0])
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(info.classify_assoc("new"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc(&ctor_name), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("via_use"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("via_glob"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("via_crate"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("via_super"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("via_pkg"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("from_submod"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("INST"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("default"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc(&non_ctor_name), AssocCallKind::KnownNonConstructor);
        prop_assert_eq!(info.classify_assoc("VERSION"), AssocCallKind::KnownNonConstructor);
        prop_assert_eq!(info.classify_assoc("eq"), AssocCallKind::KnownNonConstructor);
        prop_assert_eq!(info.classify_assoc("clone"), AssocCallKind::KnownNonConstructor);
        prop_assert_eq!(info.classify_assoc("cmp"), AssocCallKind::KnownNonConstructor);
        prop_assert_eq!(info.classify_assoc("hash"), AssocCallKind::KnownNonConstructor);
        prop_assert_eq!(info.classify_assoc("fmt"), AssocCallKind::KnownNonConstructor);
        prop_assert_eq!(info.classify_assoc("unknown_fn"), AssocCallKind::Unresolved);

        // Extra bin target that does not include `clock.rs` tests `found_targets.get(&def_key) == None`.
        dir.write("crates/demo-rt/src/main.rs", "fn main() {}\n")?;
        let ok_res = check_composition_root_isolation_with(&dir.path, &concrete, &[]);
        prop_assert_eq!(ok_res, Ok(()));

        // Constructing via Default, std::default::Default, unresolved trait, or generated ctor fails.
        for bad_call in [
            format!("let _ = demo_rt::SystemClock::{ctor_name}();"),
            "let _ = demo_rt::SystemClock::INST;".to_owned(),
            "let _ = <demo_rt::SystemClock as Default>::default();".to_owned(),
            "let _ = <demo_rt::SystemClock as core::default::Default>::default();".to_owned(),
            "let _ = <demo_rt::SystemClock as core::fmt::Debug>::unknown_method();".to_owned(),
            "let _ = <demo_rt::SystemClock as self::UnknownTrait>::foo();".to_owned(),
            "let _ = <demo_rt::SystemClock as UnknownPrelude>::foo();".to_owned(),
        ] {
            dir.write(
                "crates/demo-core/src/lib.rs",
                &format!("pub fn bad() {{ {bad_call} }}\n"),
            )?;
            let err = check_composition_root_isolation_with(&dir.path, &concrete, &[]);
            prop_assert!(err.is_err());
        }

        // Deriving Default directly or via cfg_attr is forbidden.
        for bad_derive in [
            "#[derive(Default)]\npub struct SystemClock;\n",
            "#[cfg_attr(not(test), derive(Default))]\npub struct SystemClock;\n",
        ] {
            dir.write("crates/demo-rt/src/clock.rs", bad_derive)?;
            let err = verify_concrete_port_definition_exists(&dir.path, concrete[0]);
            let is_default_err = err.as_ref().is_err_and(|m| m.contains("must not derive `Default`"));
            prop_assert!(is_default_err);
        }
    }

    #[test]
    fn defining_file_discovery_aliases_enums_and_cycles_resolve_consistently(
        _seed in 0u8..4,
    ) {
        let dir = PropTempDir::new("def-edges")?;

        // Missing and unparseable defining file fail closed.
        let missing = ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/missing.rs",
            implemented_ports: &[],
        };
        let miss_res = verify_concrete_port_definition_exists(&dir.path, missing);
        prop_assert!(miss_res.is_err());

        dir.write("crates/demo-rt/src/broken.rs", "fn bad( {")?;
        let broken = ConcreteRealWorldPort {
            defining_file: "crates/demo-rt/src/broken.rs",
            ..missing
        };
        let broken_res = verify_concrete_port_definition_exists(&dir.path, broken);
        prop_assert!(broken_res.is_err());

        // Stale definition (type not present) fails.
        dir.write("crates/demo-rt/src/empty.rs", "pub struct Other;\n")?;
        let stale = ConcreteRealWorldPort {
            defining_file: "crates/demo-rt/src/empty.rs",
            ..missing
        };
        let stale_res = verify_concrete_port_definition_exists(&dir.path, stale);
        prop_assert!(stale_res.is_err());

        // Standalone defining file (no Cargo.toml up to repo_root), enum port, inline mod,
        // non-list attrs, malformed derive, unsat cfg_attr, inherent `from(&self)`, trait const,
        // `impl Alias`, `impl ()`, `impl <W as T>::Target`, `use ::*;`, `use super::*;`, `use crate::*;`.
        dir.write(
            "standalone/clock.rs",
            concat!(
                "#[cfg(test)] pub struct SystemClock;\n",
                "#[cfg(test)] type IgnoredAlias = SystemClock;\n",
                "pub trait ClockPort { const VER: u8; fn now(&self) -> u64; }\n",
                "mod helper { pub struct Other; }\n",
                "enum OtherEnum { A }\n",
                "mod out_of_line_before;\n",
                "pub mod holder {\n",
                "    use ::*;\n",
                "    use super::Foo;\n",
                "    use super::super::super::TooFar as BadSuper;\n",
                "    use super::*;\n",
                "    use crate::*;\n",
                "    use self::*;\n",
                "    use self::SystemClock as SelfAlias;\n",
                "    use self::AliasClock;\n",
                "    use super::ClockPort;\n",
                "    #[doc = \"doc\"]\n",
                "    #[derive(Clone)]\n",
                "    #[derive(123)]\n",
                "    #[cfg_attr(false, derive(Default))]\n",
                "    #[cfg_attr(123, derive(Default))]\n",
                "    pub enum SystemClock { Live }\n",
                "    pub type AliasClock = self::SystemClock;\n",
                "    pub type DupLocal = AliasClock;\n",
                "    pub type FromBadSuper = BadSuper;\n",
                "    pub type OtherExt = ::other_crate::Thing;\n",
                "    pub type TooFar = super::super::super::Ghost;\n",
                "    pub type PairT = (SystemClock, u8);\n",
                "    pub type FromFoo = Foo;\n",
                "    pub struct Unrelated;\n",
                "    trait HasTarget { type Target; }\n",
                "    impl Unrelated {}\n",
                "    impl () {}\n",
                "    impl <Unrelated as HasTarget>::Target {}\n",
                "    impl AliasClock {\n",
                "        pub fn from(&self) -> u64 { 0 }\n",
                "        pub fn make_pair() -> PairT { (SystemClock::Live, 0) }\n",
                "        pub fn make_sa() -> SelfAlias { SystemClock::Live }\n",
                "        pub fn make_foo() -> FromFoo { SystemClock::Live }\n",
                "        #[cfg(test)] pub fn ignored_fn() {}\n",
                "        #[cfg(test)] pub const IGN_C: u8 = 0;\n",
                "        type Assoc = u8;\n",
                "    }\n",
                "    impl ClockPort for SystemClock {\n",
                "        const VER: u8 = 1;\n",
                "        fn now(&self) -> u64 { 0 }\n",
                "    }\n",
                "    mod out_of_line_decl;\n",
                "}\n",
            ),
        )?;
        let standalone = ConcreteRealWorldPort {
            defining_file: "standalone/clock.rs",
            ..missing
        };
        let info = verify_concrete_port_definition_exists(&dir.path, standalone)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(info.classify_assoc("from"), AssocCallKind::KnownNonConstructor);
        prop_assert_eq!(info.classify_assoc("make_pair"), AssocCallKind::KnownConstructor);
        prop_assert_eq!(info.classify_assoc("VER"), AssocCallKind::KnownNonConstructor);

        // Orphan defining file inside a Cargo package falls back cleanly.
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub fn ok() {}\n")?;
        dir.write("crates/demo-rt/src/orphan.rs", "pub struct OrphanClock;\n")?;
        let orphan = ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "OrphanClock",
            defining_file: "crates/demo-rt/src/orphan.rs",
            implemented_ports: &[],
        };
        let orphan_ok = verify_concrete_port_definition_exists(&dir.path, orphan);
        prop_assert!(orphan_ok.is_ok());

        // Bin-only crate with cycles, `#![cfg(test)]`, `#[cfg(test)]`, duplicate cfg struct, inline mod include.
        let bin = PropTempDir::new("bin-cycles")?;
        bin.write(
            "crates/demo-rt/Cargo.toml",
            "[package]\nname = \"demo-rt\"\nautolib = false\n[[bin]]\nname = \"demo-rt\"\npath = \"src/main.rs\"\n",
        )?;
        bin.write(
            "crates/demo-rt/src/main.rs",
            concat!(
                "#[cfg(test)] mod test_only_item;\n",
                "mod cfg_test_file;\n",
                "#[path = \"main.rs\"] mod self_cycle;\n",
                "mod inner { include!(\"clock.rs\"); }\n",
                "fn main() {}\n",
            ),
        )?;
        bin.write("crates/demo-rt/src/cfg_test_file.rs", "#![cfg(test)]\npub struct Ign;\n")?;
        bin.write(
            "crates/demo-rt/src/clock.rs",
            concat!(
                "#[cfg(feature = \"a\")] pub struct SystemClock;\n",
                "#[cfg(feature = \"b\")] pub struct SystemClock;\n",
                "impl SystemClock { pub fn new() -> Self { loop {} } }\n",
            ),
        )?;
        let bin_entry = ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        };
        let bin_ok = check_composition_root_isolation_with(&bin.path, &[bin_entry], &[]);
        prop_assert_eq!(bin_ok, Ok(()));
    }

    #[test]
    fn catalog_error_propagation_fails_closed_across_all_io_parse_and_overflow_paths(
        _seed in 0u8..2,
    ) {
        let dir = PropTempDir::new("cat-errs")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/clock.rs", "pub struct SystemClock;\n")?;
        let entry = ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        };

        // `collect_file_mod_paths_in_file` error paths.
        dir.write_bytes("crates/demo-rt/src/bad_utf8.rs", &[0xff])?;
        dir.write("crates/demo-rt/src/bad_syn.rs", "fn broken( {")?;
        for bad_lib in [
            "mod bad_utf8;\n",
            "mod bad_syn;\n",
            "#[path = 123] mod bad_p;\n",
            "#[path = 123] mod bad_in {}\n",
            "include!(\"missing.inc\");\n",
            "mod inner { include!(\"missing.inc\"); }\n",
            "include!(\"bad_syn.rs\");\n",
        ] {
            dir.write("crates/demo-rt/src/lib.rs", bad_lib)?;
            let res = verify_concrete_port_definition_exists(&dir.path, entry);
            prop_assert!(res.is_err());
        }

        // `collect_concrete_port_exports_in_file` error paths via `build_concrete_port_catalog`.
        let mut ports_by_crate = BTreeMap::new();
        ports_by_crate.insert("demo-rt", vec![entry]);
        let pkgs = vec![("demo-rt".to_owned(), dir.path.join("crates/demo-rt"))];
        for bad_lib in [
            "mod bad_utf8;\n",
            "mod bad_syn;\n",
            "#[path = 123] mod bad_p;\n",
            "#[path = 123] mod bad_in {}\n",
            "include!(\"missing.inc\");\n",
            "mod inner { include!(\"missing.inc\"); }\n",
            "include!(\"bad_syn.rs\");\n",
            "pub mod a { pub use super as b; }\n",
        ] {
            dir.write("crates/demo-rt/src/lib.rs", bad_lib)?;
            let res = build_concrete_port_catalog(
                &dir.path,
                &pkgs,
                BTreeMap::new(),
                &ports_by_crate,
            );
            prop_assert!(res.is_err());
        }

        // Invalid Cargo.toml fails both `verify_concrete_port_definition_exists` and `build_concrete_port_catalog`.
        dir.write("crates/demo-rt/Cargo.toml", "bad = = =")?;
        let bad_toml_def = verify_concrete_port_definition_exists(&dir.path, entry);
        prop_assert!(bad_toml_def.is_err());
        let bad_toml_cat = build_concrete_port_catalog(
            &dir.path,
            &pkgs,
            BTreeMap::new(),
            &ports_by_crate,
        );
        prop_assert!(bad_toml_cat.is_err());

        // Bin-only private export cycle, 260-alias chain (root & nested mod), and 4096-glob trait overflow.
        let mut chain = String::new();
        for i in 0..260 {
            let _ = writeln!(chain, "use a{} as a{i};", i + 1);
        }
        let mut g4096 = String::from("pub struct MyPort;\n");
        for i in 0..4096 {
            let _ = writeln!(g4096, "use g{i}::*;");
        }
        g4096.push_str("impl ext::MyTrait for MyPort { fn f(&self) {} }\n");

        let ov = PropTempDir::new("cat-ov")?;
        ov.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        let my_port = [ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "MyPort",
            defining_file: "crates/demo-rt/src/lib.rs",
            implemented_ports: &[],
        }];
        for bad_lib in [
            format!("pub struct MyPort;\n{chain}"),
            format!("pub struct MyPort;\nmod outer {{ mod inner {{ {chain} }} }}\n"),
            g4096,
        ] {
            ov.write("crates/demo-rt/src/lib.rs", &bad_lib)?;
            let res = check_composition_root_isolation_with(&ov.path, &my_port, &[]);
            prop_assert!(res.is_err());
        }

        let bin_ov = PropTempDir::new("cat-bin-ov")?;
        bin_ov.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        bin_ov.write(
            "crates/demo-rt/src/main.rs",
            "pub struct MyPort;\nmod a { use super as b; }\n",
        )?;
        let bin_port = [ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "MyPort",
            defining_file: "crates/demo-rt/src/main.rs",
            implemented_ports: &[],
        }];
        let bin_ov_res = check_composition_root_isolation_with(&bin_ov.path, &bin_port, &[]);
        prop_assert!(bin_ov_res.is_err());

        // Trait non-constructor reexport propagation + allowlist usage in lib target.
        let reexp = PropTempDir::new("cat-reexp")?;
        reexp.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        reexp.write(
            "crates/demo-rt/src/lib.rs",
            "pub mod clock;\npub use clock::{ClockPort, SystemClock};\n",
        )?;
        reexp.write(
            "crates/demo-rt/src/clock.rs",
            concat!(
                "pub trait ClockPort { fn now(&self) -> u64; }\n",
                "pub struct SystemClock;\n",
                "impl SystemClock { pub fn new() -> Self { Self } }\n",
                "impl ClockPort for SystemClock { fn now(&self) -> u64 { 0 } }\n",
            ),
        )?;
        reexp.write("apps/demo-app/Cargo.toml", "[package]\nname = \"demo-app\"\n")?;
        reexp.write(
            "apps/demo-app/src/lib.rs",
            "pub fn ok(c: &demo_rt::SystemClock) -> u64 { let _ = demo_rt::SystemClock::new(); <demo_rt::SystemClock as demo_rt::ClockPort>::now(c) }\n",
        )?;
        let reexp_ok = check_composition_root_isolation_with(
            &reexp.path,
            &[ConcreteRealWorldPort {
                crate_name: "demo-rt",
                type_name: "SystemClock",
                defining_file: "crates/demo-rt/src/clock.rs",
                implemented_ports: &[],
            }],
            &[CompositionRootAllowance {
                rel_file: "apps/demo-app/src/lib.rs",
                allowed_ports: &["SystemClock"],
            }],
        );
        prop_assert_eq!(reexp_ok, Ok(()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked = PropTempDir::new("cat-locked")?;
            locked.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
            locked.write("crates/demo-rt/src/lib.rs", "pub struct MyPort;\n")?;
            let bdir = locked.path.join("crates/demo-rt/src/bin");
            fs::create_dir_all(&bdir).map_err(|err| TestCaseError::fail(err.to_string()))?;
            fs::set_permissions(&bdir, fs::Permissions::from_mode(0o000))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let res = check_composition_root_isolation_with(&locked.path, &my_port, &[]);
            fs::set_permissions(&bdir, fs::Permissions::from_mode(0o755))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert!(res.is_err());
        }
    }
}
