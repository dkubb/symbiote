use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::super::{
    CompositionRootAllowance, ConcreteRealWorldPort, ExemptPortImplementation,
    check_composition_root_isolation_with, check_composition_root_isolation_with_classification,
};
use crate::domain::PublicTraitKind;
use crate::verify_checks::port_parity::PublicTraitManifestEntry;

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
            let path = base.join(format!("symbiote-prop-scan-{label}-{pid}-{id}"));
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

fn setup_scanner_fixture(label: &str) -> Result<PropTempDir, TestCaseError> {
    let dir = PropTempDir::new(label)?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub trait ClockPort { fn now(&self) -> u64; }\npub mod clock;\nmod ext;\npub use clock::SystemClock;\n",
    )?;
    dir.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "use crate::ClockPort;\n",
            "#[derive(Debug, Clone, PartialEq)]\n",
            "pub struct SystemClock;\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { Self }\n",
            "    pub fn read_readonly() -> u64 { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock { fn now(&self) -> u64 { 0 } }\n",
        ),
    )?;
    dir.write(
        "crates/demo-rt/src/ext.rs",
        "impl crate::clock::SystemClock { pub fn ok_self_non_ctor() -> u64 { Self::read_readonly() } }\n",
    )?;
    dir.write("crates/demo-core/Cargo.toml", "[package]\nname = \"demo-core\"\n")?;
    dir.write("crates/demo-core/src/lib.rs", "pub fn ok() {}\n")?;
    dir.write("apps/demo-app/Cargo.toml", "[package]\nname = \"demo-app\"\n")?;
    dir.write(
        "apps/demo-app/src/lib.rs",
        "use demo_rt::SystemClock;\npub fn wire() { let _ = SystemClock::new(); }\n",
    )?;
    Ok(dir)
}

const CONCRETE: &[ConcreteRealWorldPort] = &[ConcreteRealWorldPort {
    crate_name: "demo-rt",
    type_name: "SystemClock",
    defining_file: "crates/demo-rt/src/clock.rs",
    implemented_ports: &[],
}];

const ALLOWLIST: &[CompositionRootAllowance] = &[CompositionRootAllowance {
    rel_file: "apps/demo-app/src/lib.rs",
    allowed_ports: &["SystemClock"],
}];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn scanner_permits_all_clean_expr_variants_and_cfg_exemptions_without_false_positives(
        alias in "[A-Z][a-z]{2,5}Alias",
    ) {
        let dir = setup_scanner_fixture("clean-exprs")?;
        dir.write(
            "crates/demo-core/src/cfg_test_inc.rs",
            "#![cfg(test)]\npub fn ignored() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        dir.write("crates/demo-core/src/cycle_inc.rs", "include!(\"cycle_inc.rs\");\n")?;
        dir.write(
            "crates/demo-core/src/lib.rs",
            &format!(
                concat!(
                    "#[path = \"lib.rs\"] mod self_cycle;\n",
                    "include!(\"cfg_test_inc.rs\");\n",
                    "include!(\"cycle_inc.rs\");\n",
                    "stringify!(demo_rt::SystemClock::new());\n",
                    "const OK_C: u64 = 1;\nstatic OK_S: u64 = 2;\nstruct S {{ a: u8, b: u8 }}\n",
                    "pub struct {alias};\n",
                    "impl {alias} {{ pub fn other() {{}} pub fn f() {{ let _ = Self {{}}; Self::other(); }} }}\n",
                    "macro_rules! clean_mac {{ () => {{ 1 }}; }}\n",
                    "impl self::UnknownTrait for demo_rt::SystemClock {{}}\n",
                    "trait Tr {{\n",
                    "    type Assoc;\n",
                    "    #[cfg(test)] fn t_ig() {{ let _ = demo_rt::SystemClock::new(); }}\n",
                    "    #[cfg(test)] const C_IG: u8 = 0;\n",
                    "    #[cfg(test)] my_mac!(demo_rt::SystemClock::new());\n",
                    "    fn def_ok() {{ let _ = 1; }}\n    const DEF_C: u8 = 1;\n    my_mac!(1 + 2);\n",
                    "}}\n",
                    "impl S {{\n",
                    "    type T = u8;\n",
                    "    #[cfg(test)] fn ig() {{ let _ = demo_rt::SystemClock::new(); }}\n",
                    "    #[cfg(test)] const IC: u8 = 0;\n",
                    "    #[cfg(test)] my_mac!(demo_rt::SystemClock::new());\n",
                    "    my_mac!(1, 2);\n",
                    "}}\n",
                    "pub fn all_exprs(mut x: u8, o: Option<u8>, a: [u8; 2], f: impl core::future::Future<Output = ()>, clk: &demo_rt::SystemClock, fmt: &mut core::fmt::Formatter<'_>) {{\n",
                    "    #[cfg(test)] struct Local;\n",
                    "    #[cfg(test)] let _ignored = demo_rt::SystemClock::new();\n",
                    "    let _ = (#[cfg(test)] demo_rt::SystemClock::new(), 1);\n",
                    "    crate::ok();\n",
                    "    let _ = <u8 as Clone>::clone(&x);\n",
                    "    my_block_mac!(let _b = 1; let _c = 2;);\n",
                    "    let _uninit: u8;\n    let Some(_v) = o else {{ return; }};\n",
                    "    #[cfg(test)] my_stmt_mac!(demo_rt::SystemClock::new());\n",
                    "    my_stmt_mac!(1 + 2);\n    let _ = [1, 2];\n    x = 2;\n    _ = 1;\n",
                    "    let _ = async {{ f.await }};\n    let _ = x + 1;\n",
                    "    loop {{ if x == 0 {{ continue; }} else {{ break; }} }}\n",
                    "    let _ = x as u16;\n    let _ = || 1;\n    let _ = const {{ 1 }};\n",
                    "    let s = S {{ #[cfg(test)] a: 1, a: 1, b: 2 }};\n    let _ = s.a;\n",
                    "    for _ in 0..1 {{}}\n    let _ = a[0];\n    if let Some(_) = o {{}}\n",
                    "    match o {{ #[cfg(test)] Some(_) => {{}}, _ => {{}} }}\n    let _ = o.is_some();\n",
                    "    let _ = (1);\n    let _ = &x;\n    let _ = [0; 2];\n",
                    "    let _ = try {{ o? }};\n    let _ = (1, 2);\n    let _ = !true;\n",
                    "    let _ = unsafe {{ 1 }};\n    while false {{ yield 1; }}\n",
                    "    let _ = ::core::option::Option::<u8>::None;\n",
                    "    let _ = ::other_crate::Other {{}};\n",
                    "    let _ = <demo_rt::SystemClock as core::cmp::PartialEq>::eq(clk, clk);\n",
                    "    let _ = <demo_rt::SystemClock as core::clone::Clone>::clone(clk);\n",
                    "    let _ = <demo_rt::SystemClock as ::core::fmt::Debug>::fmt(clk, fmt);\n",
                    "    dsl!(a => b; c != d, e == f, g += h, , let $x + = 1, tail_item);\n",
                    "    repeat_extra!(1; 2 extra);\n",
                    "    my_mac!(1; let);\n",
                    "    my_mac!(1; 2 3);\n",
                    "}}\n",
                ),
                alias = alias,
            ),
        )?;
        let ok_res = check_composition_root_isolation_with(&dir.path, CONCRETE, ALLOWLIST);
        prop_assert_eq!(ok_res, Ok(()));

        // Disjoint same-crate cfg and conditional external cfg stay clean.
        dir.write(
            "crates/demo-rt/src/lib.rs",
            concat!(
                "#[cfg(feature = \"a\")] pub mod clock;\n",
                "#[cfg(feature = \"a\")] pub use clock::SystemClock;\n",
                "#[cfg(not(feature = \"a\"))]\n",
                "pub fn ok_disjoint() { let _ = crate::clock::SystemClock::new(); }\n",
            ),
        )?;
        dir.write(
            "crates/demo-core/src/lib.rs",
            "#[cfg(not(feature = \"a\"))]\npub fn ok_ext_disjoint() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;
        let disj_ok = check_composition_root_isolation_with(&dir.path, CONCRETE, ALLOWLIST);
        prop_assert_eq!(disj_ok, Ok(()));
    }

    #[test]
    fn scanner_rejects_every_non_root_construction_form_default_impl_and_macro_expansion(
        alias in "Alias[A-Z][a-z]{2,5}Clock",
    ) {
        let dir = setup_scanner_fixture("violations")?;

        // `Self::new()` and `Self` unit expr outside defining file fail.
        dir.write(
            "crates/demo-rt/src/ext.rs",
            "impl crate::clock::SystemClock { pub fn bad() -> Self { Self::new() } }\n",
        )?;
        let self_ctor = check_composition_root_isolation_with(&dir.path, CONCRETE, ALLOWLIST);
        prop_assert!(self_ctor.is_err());

        dir.write(
            "crates/demo-rt/src/ext.rs",
            "impl crate::clock::SystemClock { pub fn bad() -> Self { Self } }\n",
        )?;
        let self_unit = check_composition_root_isolation_with(&dir.path, CONCRETE, ALLOWLIST);
        prop_assert!(self_unit.is_err());

        // `impl Default` (direct or aliased) on concrete port is forbidden.
        for bad_default in [
            "impl Default for crate::clock::SystemClock { fn default() -> Self { loop {} } }\n",
            "use core::default::Default as D;\nimpl D for crate::clock::SystemClock { fn default() -> Self { loop {} } }\n",
        ] {
            dir.write("crates/demo-rt/src/ext.rs", bad_default)?;
            let def_err = check_composition_root_isolation_with(&dir.path, CONCRETE, ALLOWLIST);
            let is_def = def_err.as_ref().is_err_and(|m| m.contains("must not implement `Default`"));
            prop_assert!(is_def);
        }

        // `$crate` inside `macro_rules!` in sibling module fails.
        dir.write(
            "crates/demo-rt/src/ext.rs",
            "macro_rules! mk { () => { $crate::clock::SystemClock::new() }; }\n",
        )?;
        let dollar_err = check_composition_root_isolation_with(&dir.path, CONCRETE, ALLOWLIST);
        prop_assert!(dollar_err.is_err());

        dir.write("crates/demo-rt/src/ext.rs", "pub fn clean() {}\n")?;
        dir.write(
            "crates/demo-core/src/inc_bad.rs",
            "pub fn from_inc() { let _ = demo_rt::SystemClock::new(); }\n",
        )?;

        for snippet in [
            format!("use demo_rt::SystemClock as {alias};\npub fn bad() {{ let _ = {alias}::new(); }}\n"),
            format!("use demo_rt::*;\ntype {alias} = SystemClock;\npub fn bad() {{ let _ = {alias}::new(); }}\n"),
            "pub fn bad() { let _ = demo_rt::SystemClock; }\n".to_owned(),
            "pub fn bad() { let _ = demo_rt::SystemClock {}; }\n".to_owned(),
            "pub fn bad() { let _ = <((demo_rt::SystemClock))>::new(); }\n".to_owned(),
            "pub fn bad() { let _ = vec![demo_rt::SystemClock::new()]; }\n".to_owned(),
            "pub fn bad() { let _ = vec![demo_rt::SystemClock::new(); 2]; }\n".to_owned(),
            "pub fn bad() { let _ = matches!(demo_rt::SystemClock::new(), _); }\n".to_owned(),
            "const BAD: () = { let _ = demo_rt::SystemClock::new(); };\n".to_owned(),
            "static BAD: () = { let _ = demo_rt::SystemClock::new(); };\n".to_owned(),
            "struct X;\nimpl X { my_mac!(demo_rt::SystemClock::new()); }\n".to_owned(),
            "struct X;\nimpl X { fn a() { let _ = demo_rt::SystemClock::new(); } fn b() {} }\n".to_owned(),
            "struct X;\nimpl X { const C: () = { let _ = demo_rt::SystemClock::new(); }; }\n".to_owned(),
            "trait T { const N: u8; fn a() { let _ = demo_rt::SystemClock::new(); } fn b() {} }\n".to_owned(),
            "trait T { const C: () = { let _ = demo_rt::SystemClock::new(); }; }\n".to_owned(),
            "trait T { my_mac!(demo_rt::SystemClock::new()); }\n".to_owned(),
            "pub fn f(o: Option<u8>) { let Some(_) = o else { let _ = demo_rt::SystemClock::new(); return; }; }\n".to_owned(),
            "pub fn f() { my_stmt_mac!(demo_rt::SystemClock::new()); }\n".to_owned(),
            "pub fn a() { let _ = demo_rt::SystemClock::new(); }\npub fn b() {}\n".to_owned(),
            "pub fn a() { if demo_rt::SystemClock::new() { let x = 1; let _ = x; } }\n".to_owned(),
            "pub fn a() { match demo_rt::SystemClock::new() { _ => {} } }\n".to_owned(),
            "struct W { a: u8, b: u8 }\npub fn a() { let _ = W { a: demo_rt::SystemClock::new(), b: 1 }; }\n".to_owned(),
            "pub fn a() { let _ = (demo_rt::SystemClock::new(), { 1 }, my_mac!(1), demo_rt::SystemClock::new()); }\n".to_owned(),
            "pub fn a() { let _ = demo_rt::SystemClock::new() as my_mac!(u8); }\n".to_owned(),
            "my_file_mac!(#![allow(dead_code)] pub fn f() { let _ = demo_rt::SystemClock::new(); });\n".to_owned(),
            "macro_rules! m { ($v:ident) => { let $v = demo_rt::SystemClock::new(); }; }\n".to_owned(),
            "macro_rules! m { () => { demo_rt::SystemClock::new() }; () => { 1 }; }\n".to_owned(),
            "pub fn f() { let _ = <() as Clone>::clone; let _ = <<u8 as Clone>::Output as Clone>::clone; dsl!(let $x != $y; let $a == $b; let $c += $d; = $r; $l =; @ { demo_rt::SystemClock::new() }, @ { 1 }); }\n".to_owned(),
            "pub fn f() { dsl!(@bad (demo_rt::SystemClock::new()) (demo_rt::SystemClock::new())); }\n".to_owned(),
            "mod child { pub fn bad() { let _ = demo_rt::SystemClock::new(); } }\n".to_owned(),
            "include!(\"inc_bad.rs\");\n".to_owned(),
        ] {
            dir.write("crates/demo-core/src/lib.rs", &snippet)?;
            let err = check_composition_root_isolation_with(&dir.path, CONCRETE, ALLOWLIST);
            let is_clock_err = err.as_ref().is_err_and(|m| m.contains("demo-rt::SystemClock"));
            prop_assert!(is_clock_err);
        }

        // Nested construction inside an exempt struct literal in a defining file is still caught.
        dir.write("crates/demo-core/src/lib.rs", "pub fn ok() {}\n")?;
        dir.write("crates/demo-cli/Cargo.toml", "[package]\nname = \"demo-cli\"\n")?;
        dir.write("crates/demo-cli/src/lib.rs", "pub mod runner;\n")?;
        dir.write(
            "crates/demo-cli/src/runner.rs",
            "pub struct Runner { pub c: demo_rt::SystemClock }\nimpl Runner { pub fn new() -> Self { Self { c: demo_rt::SystemClock::new() } } }\n",
        )?;
        let nested_concrete = [
            CONCRETE[0],
            ConcreteRealWorldPort {
                crate_name: "demo-cli",
                type_name: "Runner",
                defining_file: "crates/demo-cli/src/runner.rs",
                implemented_ports: &[],
            },
        ];
        let nested_err =
            check_composition_root_isolation_with(&dir.path, &nested_concrete, ALLOWLIST);
        prop_assert!(nested_err.is_err());

        // Non-path `impl ClockPort for <Ty>` formatting variants.
        let cls = PropTempDir::new("non-path")?;
        cls.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        cls.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\n")?;
        cls.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
        let manifest = [PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: PublicTraitKind::Port,
        }];
        for (self_ty, expected) in [
            ("()", "()"),
            ("(u8, u8)", "(...)"),
            ("[u8]", "[_]"),
            ("[u8; 2]", "[_; _]"),
            ("dyn Send", "dyn _"),
            ("*const u8", "*_"),
            ("fn()", "<non-path>"),
            ("<Wrap as Assoc>::Item", "<non-path>"),
            ("(MyWrapped)", "MyWrapped"),
            ("crate::MyWrapped", "MyWrapped"),
        ] {
            cls.write(
                "crates/demo-consumer/src/lib.rs",
                &format!(
                    "struct MyWrapped;\nstruct Wrap;\ntrait Assoc {{ type Item; }}\nimpl core::fmt::Debug for MyWrapped {{}}\nimpl demo_rt::ClockPort for {self_ty} {{}}\n"
                ),
            )?;
            let err = check_composition_root_isolation_with_classification(
                &cls.path,
                &[],
                &[],
                &manifest,
                &[],
            );
            let matched = err
                .as_ref()
                .is_err_and(|m| m.contains(&format!("demo-consumer::{expected}")));
            prop_assert!(matched);
        }

        // Exempt blanket `&T` is ignored and concrete exempt passes.
        cls.write(
            "crates/demo-consumer/src/lib.rs",
            "pub struct MyWrapped;\nimpl<T: demo_rt::ClockPort + ?Sized> demo_rt::ClockPort for &T {}\nimpl demo_rt::ClockPort for MyWrapped {}\n",
        )?;
        let exempt_ok = check_composition_root_isolation_with_classification(
            &cls.path,
            &[],
            &[],
            &manifest,
            &[ExemptPortImplementation {
                crate_name: "demo-consumer",
                type_name: "MyWrapped",
                port_trait: "ClockPort",
                rationale: "pure",
            }],
        );
        prop_assert_eq!(exempt_ok, Ok(()));
    }

    #[test]
    fn scanner_propagates_all_io_parse_include_alias_and_glob_overflow_errors(
        _seed in 0u8..2,
    ) {
        let dir = PropTempDir::new("scan-errs")?;
        dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\npub struct MyPort;\n")?;
        dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
        dir.write_bytes("crates/demo-consumer/src/bad_utf8.rs", &[0xff])?;
        dir.write("crates/demo-consumer/src/bad_syn.rs", "fn broken( {")?;
        dir.write("crates/demo-consumer/src/inc_err.rs", "#[path = 123] mod bad;\n")?;

        let concrete = [ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "MyPort",
            defining_file: "crates/demo-rt/src/lib.rs",
            implemented_ports: &[],
        }];
        let port_manifest = [PublicTraitManifestEntry {
            crate_name: "demo-rt",
            trait_name: "ClockPort",
            kind: PublicTraitKind::Port,
        }];

        let mut chain = String::new();
        for i in 0..260 {
            let _ = writeln!(chain, "use a{} as a{i};", i + 1);
        }
        let mut g4096 = String::new();
        for i in 0..4096 {
            let _ = writeln!(g4096, "use g{i}::*;");
        }

        for bad_consumer in [
            chain.clone(),
            "mod bad_utf8;\n".to_owned(),
            "mod bad_syn;\n".to_owned(),
            "include!(\"bad_utf8.rs\");\n".to_owned(),
            "include!(\"bad_syn.rs\");\n".to_owned(),
            "include!(\"inc_err.rs\");\n".to_owned(),
            "pub fn f() { let _ = include!(\"bad_utf8.rs\"); }\n".to_owned(),
            "pub fn f() { let _ = include!(\"bad_syn.rs\"); }\n".to_owned(),
            format!("{g4096}type A = ext::T;\n"),
            format!("{g4096}impl ext::T {{}}\n"),
            format!("{g4096}impl ext::T for () {{}}\n"),
            format!("{g4096}use demo_rt::MyPort;\nimpl ext::T for MyPort {{}}\n"),
            format!("{g4096}pub fn f() {{ let _ = ext::T::foo(); }}\n"),
            format!("{g4096}pub fn f() {{ let _ = (<ext::T>::foo(), 1); }}\n"),
            format!("{g4096}use demo_rt::MyPort;\npub fn f() {{ let _ = <MyPort as ext::T>::foo(); }}\n"),
            format!("{g4096}pub fn f() {{ let _ = ext::T {{}}; }}\n"),
            format!("mod inner {{ {g4096}type A = ext::T; }}\n"),
            format!("pub fn f() {{ {g4096}type A = ext::T; }}\n"),
            format!("my_mac!(#![allow(unused)] {g4096}type A = ext::T;);\n"),
            "const C: () = { include!(\"missing.rs\"); };\n".to_owned(),
            "static S: () = { include!(\"missing.rs\"); };\n".to_owned(),
            "trait T { fn f() { include!(\"missing.rs\"); } }\n".to_owned(),
            "trait T { const C: () = { include!(\"missing.rs\"); }; }\n".to_owned(),
            "trait T { include!(\"missing.rs\"); }\n".to_owned(),
            "struct Foo; impl Foo { fn f() { include!(\"missing.rs\"); } }\n".to_owned(),
            "struct Foo; impl Foo { const C: () = { include!(\"missing.rs\"); }; }\n".to_owned(),
            "struct Foo; impl Foo { include!(\"missing.rs\"); }\n".to_owned(),
            "#[path = 123] mod inner {}\n".to_owned(),
            format!("mod inner {{ {chain} }}\n"),
            "mod inner { include!(\"missing.rs\"); }\n".to_owned(),
            "mod inner { fn f() { include!(\"missing.rs\"); } }\n".to_owned(),
            "#[path = 123] mod sub;\n".to_owned(),
            format!("pub fn f() {{ {chain} }}\n"),
            "pub fn f() { include!(\"missing.rs\"); }\n".to_owned(),
            "pub fn f(y: Option<u8>) { let Some(_) = y else { include!(\"missing.rs\"); return; }; }\n".to_owned(),
            "pub fn f() { fn inner() { include!(\"missing.rs\"); } }\n".to_owned(),
            "pub fn f() { let _ = ({ include!(\"missing.rs\"); }, 1); }\n".to_owned(),
            "pub fn f() { ({ include!(\"missing.rs\"); }, 1); }\n".to_owned(),
            "pub fn f() { my_mac!(include!(\"missing.rs\")); }\n".to_owned(),
            "my_mac!(include!(\"missing.rs\"));\n".to_owned(),
            "my_mac!(include!(\"missing.rs\"); 2);\n".to_owned(),
            "my_mac!(1; include!(\"missing.rs\"));\n".to_owned(),
            format!("my_mac!(#![allow(unused)] {chain});\n"),
            "dsl!(include!(\"missing.rs\") => @bad);\n".to_owned(),
            "dsl!(@bad => include!(\"missing.rs\"));\n".to_owned(),
            "dsl!(include!(\"missing.rs\") = @bad);\n".to_owned(),
            "dsl!(let $x = include!(\"missing.rs\"));\n".to_owned(),
            "dsl!(@bad (include!(\"missing.rs\")));\n".to_owned(),
            "macro_rules! m { () => { include!(\"missing.rs\") }; }\n".to_owned(),
        ] {
            dir.write("crates/demo-consumer/src/lib.rs", &bad_consumer)?;
            let res = check_composition_root_isolation_with_classification(
                &dir.path,
                &concrete,
                &[],
                &port_manifest,
                &[],
            );
            prop_assert!(res.is_err());
        }

        // `impl ext::T for MyPort` with empty `port_manifest` (record_port_impls = false).
        dir.write(
            "crates/demo-consumer/src/lib.rs",
            &format!("{g4096}use demo_rt::MyPort;\nimpl ext::T for MyPort {{}}\n"),
        )?;
        let no_manifest_err = check_composition_root_isolation_with(&dir.path, &concrete, &[]);
        prop_assert!(no_manifest_err.is_err());
    }
}
