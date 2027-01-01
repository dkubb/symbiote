use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{check_verin_crates_enable_verus, source_uses_verin_macros};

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
            let path = base.join(format!("symbiote-prop-verinverus-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(TestCaseError::fail(format!("create_dir failed: {err}"))),
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        }
        fs::write(&target, bytes).map_err(|err| TestCaseError::fail(format!("write failed: {err}")))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn ident_slug() -> impl Strategy<Value = String> {
    "[a-z]{3,6}".prop_map(|s| format!("v_{s}"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn verin_scope_graph_detects_all_direct_aliased_and_reexported_verin_forms(
        alias in ident_slug(),
        mod_a in ident_slug(),
    ) {
        let detected = [
            "#[verin::domain(1..=7)] pub struct S(u8);".to_owned(),
            "#[::verin::domain(1..=7)] pub struct S(u8);".to_owned(),
            "#[::verin::prelude::domain(1..=7)] pub struct S(u8);".to_owned(),
            "#![verin::domain(1..=2)] pub struct S;".to_owned(),
            format!("use verin::domain as {alias}; #[{alias}(1..=7)] pub struct S(u8);"),
            format!("use verin as {alias}; #[{alias}::domain(1..=7)] pub struct S(u8);"),
            format!("use ::verin::{{self as {alias}, model as m}}; #[m] pub struct S;"),
            "use verin::*; #[closed_set] pub enum E { A }".to_owned(),
            format!("extern crate verin as {alias}; #[{alias}::closed_set] pub enum E {{ A }}"),
            "#[cfg_attr(all(), verin::domain(1..=7))] pub struct S(u8);".to_owned(),
            "use verin::prelude::*; #[domain(1..=7)] pub struct S(u8);".to_owned(),
            "#[verin::prelude::domain(1..=7)] pub struct S(u8);".to_owned(),
            format!("use verin::prelude as {alias}; #[{alias}::model] pub struct S;"),
            "#[verin::r#domain(1..=7)] pub struct S(u8);".to_owned(),
            format!("use verin::domain as {alias}; mod {mod_a} {{ use super::{alias}; #[{alias}(1..=7)] pub struct S(u8); }}"),
            format!("use verin::domain as {alias}; mod {mod_a} {{ #[super::{alias}(1..=7)] pub struct S(u8); }}"),
            format!("mod {mod_a} {{ pub use verin::domain as {alias}; }} use self::{mod_a}::{alias}; #[{alias}(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin::domain as {alias}; }} #[self::{mod_a}::{alias}(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin::domain as {alias}; }} use {mod_a}::*; #[{alias}(1..=7)] pub struct S(u8);"),
            format!("mod {mod_a} {{ pub mod b {{ pub use verin::domain as {alias}; }} }} mod c {{ use super::{mod_a}::b::{alias}; #[{alias}(1..=7)] struct S(u8); }}"),
            format!("mod {mod_a} {{ pub mod b {{ pub use verin::domain as {alias}; }} }} use {mod_a}::b::*; #[{alias}(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin as v; }} use {mod_a}::v as {alias}; #[{alias}::domain(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin as v; }} use {mod_a}::v::*; #[domain(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin::prelude as p; }} use {mod_a}::p as {alias}; #[{alias}::domain(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin::prelude as p; }} use {mod_a}::p::*; #[domain(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin as v; }} use {mod_a}::v::prelude as {alias}; #[{alias}::domain(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin as v; }} use {mod_a}::v::prelude::*; #[domain(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin as v; }} use {mod_a}::v::domain as {alias}; #[{alias}(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin as v; }} use {mod_a}::v::prelude::domain as {alias}; #[{alias}(1..=2)] struct S(u8);"),
            format!("mod {mod_a} {{ pub use verin::prelude as p; }} use {mod_a}::p::domain as {alias}; #[{alias}(1..=2)] struct S(u8);"),
            "#[crate::verin::domain(1..=2)] struct S(u8);".to_owned(),
            "#[crate::verin::prelude::domain(1..=2)] struct S(u8);".to_owned(),
            format!("mod u; use crate::u::verin as {alias}; #[{alias}::domain(1..=2)] struct S(u8);"),
            "mod u; use crate::u::verin::*; #[domain(1..=2)] struct S(u8);".to_owned(),
            format!("mod u; use crate::u::verin::prelude as {alias}; #[{alias}::domain(1..=2)] struct S(u8);"),
            "mod u; use crate::u::verin::prelude::*; #[domain(1..=2)] struct S(u8);".to_owned(),
            format!("mod u; use crate::u::verin::prelude::domain as {alias}; #[{alias}(1..=2)] struct S(u8);"),
            format!("use ::verin::prelude::domain as {alias}; #[{alias}(1..=2)] struct S(u8);"),
            format!("use verin::prelude as p; use p as {alias}; #[{alias}::domain(1..=2)] struct S(u8);"),
            "use verin::prelude as p; use p::*; #[domain(1..=2)] struct S(u8);".to_owned(),
            format!("use verin::prelude as p; use p::domain as {alias}; #[{alias}(1..=2)] struct S(u8);"),
            format!("use verin::domain as d; use d as {alias}; #[{alias}(1..=2)] struct S(u8);"),
            format!("pub mod {mod_a} {{ pub use crate::{mod_a} as x; pub use verin::domain as {alias}; }} #[{mod_a}::x::{alias}(1..=7)] struct S(u8);"),
            format!("pub mod {mod_a} {{ pub use crate as root_m; pub use verin::domain as {alias}; }} #[{mod_a}::root_m::{mod_a}::{alias}(1..=7)] struct S(u8);"),
        ];
        for src in detected {
            prop_assert_eq!(source_uses_verin_macros(&src), Ok(true));
        }

        let clean = format!(
            "/* #[verin::domain(1..=7)] */\n\
            pub const S: &str = \"#[verin::domain(1..=7)]\";\n\
            pub mod {mod_a} {{ pub use crate::{mod_a} as x; pub use verin; pub use verin::prelude as pre; pub use verin::domain; }}\n\
            use super::super::something;\n\
            use verin::not_a_macro;\n\
            use ::other::verin;\n\
            use {mod_a}::domain::*;\n\
            use {mod_a}::verin::other;\n\
            use {mod_a}::verin::domain::*;\n\
            use {mod_a}::verin::prelude::other as pother;\n\
            use {mod_a}::verin::prelude::domain::*;\n\
            use {mod_a}::pre::other as pre_other;\n\
            use {mod_a}::pre::domain::*;\n\
            use super::verin::other as so;\n\
            use super::verin::domain::*;\n\
            use verin::other as vo;\n\
            use verin::domain::*;\n\
            use verin::prelude::other as vpo;\n\
            use verin::prelude::domain::*;\n\
            use verin::prelude as p;\n\
            use p::other as po;\n\
            use p::domain::*;\n\
            use verin::domain as d;\n\
            use d::*;\n\
            use ::other_crate::prelude;\n\
            use other_crate::prelude::domain;\n\
            use ::single_leading;\n\
            use single_other;\n\
            #[super::super::unknown]\n\
            #[cfg_attr(all(), bad = ,)]\n\
            #[cfg_attr]\n\
            #[cfg_attr(feature = \"x\", allow(dead_code))]\n\
            #[other::unknown]\n\
            #[::verin::other]\n\
            #[::verin::prelude::other]\n\
            #[::other_crate::domain]\n\
            #[::single_attr]\n\
            #[crate::verin::other]\n\
            #[crate::verin::prelude::other]\n\
            #[domain(1..=7)]\n\
            struct Plain;\n\
            mod external_missing;\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&clean), Ok(false));

        let parse_err = source_uses_verin_macros("struct Broken(").is_err();
        prop_assert!(parse_err);
    }

    #[test]
    fn verin_ast_walker_inspects_all_items_blocks_macros_and_token_streams(
        name in ident_slug(),
    ) {
        let detected = [
            format!("#[verin::model] union {name} {{ a: u8 }}"),
            format!("#[verin::domain(1..=2)] type {name} = u8;"),
            format!("#[verin::domain(1..=2)] const {name}: u8 = 1;"),
            "const _: () = { #[verin::domain(1..=2)] struct L(u8); };".to_owned(),
            format!("#[verin::domain(1..=2)] static {name}: u8 = 1;"),
            "static INIT: () = { use verin::model as m; #[m] struct M; };".to_owned(),
            format!("#[verin::model] fn {name}() {{}}"),
            "#[verin::model] println!();".to_owned(),
            format!("#[verin::model] mod {name} {{}}"),
            format!("#[verin::model] impl {name} {{}}"),
            format!("impl {name} {{ #[verin::model] fn f() {{}} }}"),
            format!("impl {name} {{ fn f() {{ #[verin::domain(1..=2)] struct L(u8); }} }}"),
            format!("impl {name} {{ #[verin::model] const C: u8 = 1; }}"),
            format!("impl {name} {{ const C: () = {{ #[verin::closed_set] enum E {{ A }} }}; }}"),
            format!("impl {name} {{ #[verin::model] type T = u8; }}"),
            format!("impl {name} {{ #[verin::model] m!(); }}"),
            format!("impl {name} {{ m!(#[verin::domain(1..=2)] struct L(u8);); }}"),
            format!("#[verin::model] trait {name} {{}}"),
            format!("trait {name} {{ #[verin::model] fn f(); }}"),
            format!("trait {name} {{ fn f() {{ #[verin::domain(1..=2)] struct L(u8); }} }}"),
            format!("trait {name} {{ #[verin::model] const C: u8; }}"),
            format!("trait {name} {{ const C: () = {{ #[verin::domain(1..=2)] struct L(u8); }}; }}"),
            format!("trait {name} {{ #[verin::model] type A; }}"),
            format!("trait {name} {{ #[verin::model] m!(); }}"),
            format!("trait {name} {{ m!(#[verin::domain(1..=2)] struct L(u8);); }}"),
            "fn f() { #[verin::model] let x = 1; }".to_owned(),
            "fn f() { let _ = { #[verin::domain(1..=2)] struct L(u8); }; }".to_owned(),
            "fn f(o: Option<u8>) { let Some(_) = o else { #[verin::domain(1..=2)] struct L(u8); return; }; }".to_owned(),
            "fn f() { { #[verin::domain(1..=2)] struct L(u8); } }".to_owned(),
            "fn f() { #[verin::model] println!(); }".to_owned(),
            "fn f() { define_type! { #[verin::domain(1..=2)] struct L(u8); } }".to_owned(),
            "const C: () = m!(#[verin::domain(1..=2)] ???);".to_owned(),
            "const C: ((), ()) = ({ #[verin::domain(1..=2)] struct A(u8); }, { #[verin::domain(1..=2)] struct B(u8); });".to_owned(),
            "const C: ((), ()) = (m!(#[verin::domain(1..=2)] ???), m!(#[verin::domain(1..=2)] ???));".to_owned(),
            "macro_rules! mk { ($n:ident) => { #[verin::domain(1..=7)] pub struct $n(u8); }; }".to_owned(),
            "wrap!(#![verin::domain(1..=2)] struct S(u8););".to_owned(),
            "wrap!(#![local_dom(1..=2)] use verin::domain as local_dom; struct S(u8););".to_owned(),
            "wrap!(mod m { #[verin::domain(1..=2)] struct S(u8); });".to_owned(),
            "wrap!(#![verin::domain(1..=2)] ???);".to_owned(),
            "wrap!(use verin::domain as d; #[d(1..=2)] ???);".to_owned(),
            "macro_rules! fwd1 { ($m:meta) => { #![$m] }; }\nfwd1!(#[verin::domain(1..=2)] ???);".to_owned(),
            "macro_rules! fwd2 { ($m:meta) => { #[$m] struct S; }; }\nfwd2!(#[verin::domain(1..=2)] ???);".to_owned(),
            "macro_rules! fwd3 { ($t:tt) => { $unbound $t }; }\nmacro_rules! fwd3 { ($t:tt) => { { $t } }; }\nfwd3!(#[verin::domain(1..=2)] ???);".to_owned(),
            "macro_rules! eat { ($x:ident) => { struct $x; }; }\nwrap!(foo::eat!(#[verin::domain(1..=2)] ???) ???);".to_owned(),
            "wrap!(macro_rules! inner { () => { #[verin::domain(1..=2)] struct S(u8); }; } ???);".to_owned(),
        ];
        for src in detected {
            prop_assert_eq!(source_uses_verin_macros(&src), Ok(true));
        }

        let clean = format!(
            "const S: &str = stringify!(#[verin::domain(1..=7)]);\n\
            const CLEAN_BLOCK: u8 = {{ 1 + 2 }};\n\
            macro_rules! eat {{ ($x:ident) => {{ #(x) #+(x) #!(x) #+[x] +![x] #![allow(all)] struct $x; }}; }}\n\
            eat!(#[verin::domain(1..=2)] X);\n\
            wrap!(eat!(#[verin::domain(1..=2)] struct Ignored;) ???);\n\
            wrap!(\n\
                let a = 1; eat!(#[verin::domain(1..=2)] struct Ignored;)\n\
                other ! not_mr {{}}\n\
                foo + (bar)\n\
                other_mac!(struct Z;)\n\
                ::eat!(struct A;)\n\
                foo:+eat!(struct B;)\n\
                foo+:eat!(struct C;)\n\
                macro_rules! inner_ok {{ () => {{ struct S; }}; }}\n\
                macro_rules + not_a_macro {{}}\n\
                #![allow(all)] stringify!(#[verin::domain(1..=2)])\n\
                #(not_bracket) #+(not_bang) #!(not_bracket) #+[x] +![x]\n\
                ???\n\
            );\n\
            impl {name} {{ fn verbatim_item(); const C: u8 = 1; type T = u8; fn f(o: Option<u8>) {{ let x; let Some(_) = o else {{ return; }}; println!(\"ok\"); let _ = (1, 2); }} }}\n\
            trait Tr {{ default fn verbatim_trait() {{}} fn no_body(); const C: u8; type A; }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&clean), Ok(false));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn repo_scan_enforces_verus_metadata_across_multifile_crates_and_io_errors(
        pkg in "pkg-[a-z]{3,6}",
    ) {
        let xtask_only = PropTempDir::new("xtask-no-manifest")?;
        fs::create_dir_all(xtask_only.path.join("xtask"))
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(check_verin_crates_enable_verus(&xtask_only.path), Ok(()));

        let dir = PropTempDir::new("multifile")?;
        dir.write("crates/README.md", "ignored\n")?;
        dir.write("crates/no-manifest/src/lib.rs", "#[verin::domain(1..=2)] struct Ign(u8);\n")?;
        dir.write(
            &format!("crates/{pkg}/Cargo.toml"),
            &format!("[package]\nname = \"{pkg}\"\n[package.metadata.verus]\nverify = true\n"),
        )?;
        dir.write(
            &format!("crates/{pkg}/src/lib.rs"),
            concat!(
                "pub mod child;\n",
                "#[path = \"child.rs\"] mod dup_child;\n",
                "#[path = \"sub\"] mod inline_with_path { mod leaf; }\n",
                "pub mod pub_inline { pub struct P; }\n",
                "mod missing;\n",
            ),
        )?;
        dir.write(&format!("crates/{pkg}/src/child.rs"), "#![verin::domain(1..=2)]\npub struct C;\n")?;
        dir.write(&format!("crates/{pkg}/src/sub/leaf.rs"), "pub struct Leaf;\n")?;
        dir.write(
            "crates/item-root/Cargo.toml",
            "[package]\nname = \"item-root\"\n[package.metadata.verus]\nverify = true\n",
        )?;
        dir.write("crates/item-root/src/lib.rs", "#[verin::domain(1..=2)] pub struct R(u8);\n")?;
        dir.write(
            "crates/item-child/Cargo.toml",
            "[package]\nname = \"item-child\"\n[package.metadata.verus]\nverify = true\n",
        )?;
        dir.write("crates/item-child/src/lib.rs", "mod ch;\n")?;
        dir.write("crates/item-child/src/ch.rs", "#[verin::domain(1..=2)] pub struct Ch(u8);\n")?;
        dir.write("crates/plain/Cargo.toml", "[package]\nname = \"plain\"\n")?;
        dir.write("crates/plain/src/lib.rs", "mod extra;\n")?;
        dir.write("crates/plain/src/extra.rs", "pub struct Extra;\n")?;
        dir.write("apps/app/Cargo.toml", "[package]\nname = \"app\"\n")?;
        dir.write("apps/app/src/main.rs", "fn main() {}\n")?;
        dir.write(
            "xtask/Cargo.toml",
            "[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n",
        )?;
        dir.write("xtask/src/main.rs", "#![verin::domain(1..=2)]\nfn main() {}\n")?;
        prop_assert_eq!(check_verin_crates_enable_verus(&dir.path), Ok(()));

        // Unverified crate with a verin inner attribute in a child module fails.
        dir.write(&format!("crates/{pkg}/Cargo.toml"), &format!("[package]\nname = \"{pkg}\"\n"))?;
        let unverified_err = check_verin_crates_enable_verus(&dir.path).is_err();
        prop_assert!(unverified_err);

        // Unverified crates with root inner attr, root item attr, and child item attr all fail.
        let unverified_root_inner = PropTempDir::new("unverified-root-inner")?;
        unverified_root_inner.write("crates/d/Cargo.toml", "[package]\nname = \"d\"\n")?;
        unverified_root_inner
            .write("crates/d/src/lib.rs", "#![verin::domain(1..=2)]\npub struct R;\n")?;
        prop_assert!(check_verin_crates_enable_verus(&unverified_root_inner.path).is_err());

        let unverified_root_item = PropTempDir::new("unverified-root-item")?;
        unverified_root_item.write("crates/d/Cargo.toml", "[package]\nname = \"d\"\n")?;
        unverified_root_item
            .write("crates/d/src/lib.rs", "#[verin::domain(1..=2)] pub struct R(u8);\n")?;
        prop_assert!(check_verin_crates_enable_verus(&unverified_root_item.path).is_err());

        let unverified_child_item = PropTempDir::new("unverified-child-item")?;
        unverified_child_item.write("crates/d/Cargo.toml", "[package]\nname = \"d\"\n")?;
        unverified_child_item.write("crates/d/src/lib.rs", "mod ch;\n")?;
        unverified_child_item
            .write("crates/d/src/ch.rs", "#[verin::domain(1..=2)] pub struct Ch(u8);\n")?;
        prop_assert!(check_verin_crates_enable_verus(&unverified_child_item.path).is_err());

        // Unverified apps/ package defining a verin attribute fails with exact diagnostic prefix.
        let unverified_app = PropTempDir::new("unverified-app")?;
        unverified_app.write("apps/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
        unverified_app
            .write("apps/demo/src/main.rs", "#[verin::domain(1..=2)] struct AppBad(u8);\n")?;
        let app_err_ok = check_verin_crates_enable_verus(&unverified_app.path)
            .as_ref()
            .is_err_and(|m| {
                m.starts_with("`apps/demo` defines ")
                    && m.contains("[package.metadata.verus] verify = true")
            });
        prop_assert!(app_err_ok);

        // Malformed or invalid UTF-8 Cargo.toml fails before broken src files are parsed.
        dir.write(&format!("crates/{pkg}/src/child.rs"), "struct Broken(")?;
        dir.write(&format!("crates/{pkg}/Cargo.toml"), "bad = = =")?;
        let bad_toml = check_verin_crates_enable_verus(&dir.path);
        prop_assert!(
            bad_toml.as_ref().is_err_and(|m| m.contains("failed to parse ") && m.contains("Cargo.toml"))
        );
        dir.write_bytes(&format!("crates/{pkg}/Cargo.toml"), &[0xff])?;
        let utf8_toml = check_verin_crates_enable_verus(&dir.path);
        prop_assert!(
            utf8_toml.as_ref().is_err_and(|m| m.contains("failed to read ") && m.contains("Cargo.toml"))
        );

        // Valid verify = false reports exact child.rs and lib.rs syntax and UTF-8 diagnostics.
        dir.write(
            &format!("crates/{pkg}/Cargo.toml"),
            &format!("[package]\nname = \"{pkg}\"\n[package.metadata.verus]\nverify = false\n"),
        )?;
        let bad_child = check_verin_crates_enable_verus(&dir.path);
        prop_assert!(
            bad_child.as_ref().is_err_and(|m| m.contains("failed to parse ") && m.contains("child.rs"))
        );
        dir.write_bytes(&format!("crates/{pkg}/src/child.rs"), &[0xff])?;
        let utf8_child = check_verin_crates_enable_verus(&dir.path);
        prop_assert!(
            utf8_child.as_ref().is_err_and(|m| m.contains("failed to read ") && m.contains("child.rs"))
        );

        dir.write(&format!("crates/{pkg}/src/lib.rs"), "struct Broken(")?;
        let bad_lib = check_verin_crates_enable_verus(&dir.path);
        prop_assert!(
            bad_lib.as_ref().is_err_and(|m| m.contains("failed to parse ") && m.contains("lib.rs"))
        );
        dir.write_bytes(&format!("crates/{pkg}/src/lib.rs"), &[0xff])?;
        let utf8_lib = check_verin_crates_enable_verus(&dir.path);
        prop_assert!(
            utf8_lib.as_ref().is_err_and(|m| m.contains("failed to read ") && m.contains("lib.rs"))
        );

        // Enabling verify = true on the same broken src skips AST scanning cleanly.
        dir.write(
            &format!("crates/{pkg}/Cargo.toml"),
            &format!("[package]\nname = \"{pkg}\"\n[package.metadata.verus]\nverify = true\n"),
        )?;
        prop_assert_eq!(check_verin_crates_enable_verus(&dir.path), Ok(()));

        let nested = PropTempDir::new("nested-err")?;
        nested.write("crates/d/Cargo.toml", "[package]\nname = \"d\"\n")?;
        nested.write("crates/d/src/lib.rs", "mod a { mod b; }\n")?;
        nested.write("crates/d/src/a/b.rs", "struct Broken(")?;
        let nested_err = check_verin_crates_enable_verus(&nested.path).is_err();
        prop_assert!(nested_err);

        let deep = PropTempDir::new("deep-err")?;
        deep.write("crates/d/Cargo.toml", "[package]\nname = \"d\"\n")?;
        deep.write("crates/d/src/lib.rs", "mod outer;\n")?;
        deep.write("crates/d/src/outer.rs", "mod inner;\n")?;
        deep.write("crates/d/src/outer/inner.rs", "struct Broken(")?;
        let deep_err = check_verin_crates_enable_verus(&deep.path).is_err();
        prop_assert!(deep_err);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked_crates = PropTempDir::new("locked-crates")?;
            let cdir = locked_crates.path.join("crates");
            fs::create_dir_all(&cdir).map_err(|e| TestCaseError::fail(e.to_string()))?;
            fs::set_permissions(&cdir, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let err_c = check_verin_crates_enable_verus(&locked_crates.path).is_err();
            drop(fs::set_permissions(&cdir, fs::Permissions::from_mode(0o755)));
            prop_assert!(err_c);

            let locked_src = PropTempDir::new("locked-src")?;
            locked_src.write("crates/d/Cargo.toml", "[package]\nname = \"d\"\n")?;
            let sdir = locked_src.path.join("crates/d/src/locked");
            fs::create_dir_all(&sdir).map_err(|e| TestCaseError::fail(e.to_string()))?;
            fs::set_permissions(&sdir, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let err_s = check_verin_crates_enable_verus(&locked_src.path).is_err();
            drop(fs::set_permissions(&sdir, fs::Permissions::from_mode(0o755)));
            prop_assert!(err_s);
        }
    }

    #[test]
    fn nested_verin_scope_overlays_match_isomorphic_visibility_and_rollback(
        alias in ident_slug(),
        depth in 1usize..=4,
        trigger_inner in any::<bool>(),
    ) {
        use std::fmt::Write as _;

        // Nested blocks inherit outer aliases and mod edges without suffix fallback.
        let mut src = String::from(
            "mod exports { pub use verin::domain as base_dom; }\n\
            macro_rules! eat { ($x:ident) => { struct $x; }; }\n\
            fn scoped() {\n",
        );
        let _ = write!(
            src,
            "    {{\n\
                 use exports as e;\n\
                 use e::base_dom as {alias};\n\
                 macro_rules! local_eat {{ ($x:ident) => {{ struct $x; }}; }}\n\
                 macro_rules! eat {{ ($($t:tt)*) => {{ $($t)* }}; }}\n\
                 local_eat!(#[{alias}(1..=2)] struct Ignored(u8););\n\
                 eat!(struct Clean;);\n",
        );
        for level in 0..depth {
            let _ = writeln!(src, "        {{ use std::fmt as fmt_{level};");
        }
        if trigger_inner {
            let _ = writeln!(src, "        #[{alias}(1..=2)] struct Caught(u8);");
        } else {
            src.push_str("        struct Plain;\n");
        }
        for _ in 0..depth {
            src.push_str("        }\n");
        }
        src.push_str("    }\n");
        let _ = write!(
            src,
            "    {{\n\
                 #[{alias}(1..=2)] struct Unrelated(u8);\n\
                 eat!(#[verin::domain(1..=2)] struct StillIgnored(u8););\n\
             }}\n\
             wrap!(use verin::domain as tok_{alias}; struct OkTok; ???);\n\
             wrap!(#[tok_{alias}(1..=2)] struct UnrelatedTok(u8); ???);\n\
            }}\n",
        );
        prop_assert_eq!(source_uses_verin_macros(&src), Ok(trigger_inner));

        // Qualified path through an enclosing module alias inside a nested overlay hits.
        let qual_src = format!(
            "mod exports {{ pub use verin::domain as {alias}; }}\n\
             fn f() {{ use exports as e; {{ use std::fmt; #[e::{alias}(1..=2)] struct Q(u8); }} }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&qual_src), Ok(true));

        // Block-local module glob export reaches an inline child mod via use super::* and hits.
        let glob_child_src = format!(
            "fn f() {{ mod le {{ pub use verin::domain as {alias}; }} use le::*; mod inner {{ use super::*; #[{alias}(1..=2)] struct G(u8); }} }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&glob_child_src), Ok(true));

        // Nested item and token overlays inherit non-root parent module resolution for super:: paths.
        let item_parent_super = format!(
            "mod outer {{ use verin::domain as {alias};\n\
             mod m {{ fn f() {{ use std::fmt; #[super::{alias}(1..=2)] struct X(u8); }} }} }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&item_parent_super), Ok(true));
        let token_parent_super = format!(
            "mod outer {{ use verin::domain as {alias};\n\
             mod m {{ wrap!(use std::fmt; #[super::{alias}(1..=2)] struct X(u8); ???); }} }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&token_parent_super), Ok(true));

        // Token-level local use bindings inherit non-root enclosing function aliases.
        let tok_inherit = format!(
            "fn f() {{ use verin::domain as {alias}; wrap!(use std::fmt; #[{alias}(1..=2)] struct X(u8); ???); }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&tok_inherit), Ok(true));

        // Macro body resolves public crate:: exports without exposing private root aliases.
        let priv_mac = format!("use verin::domain as {alias};\nsample! {{ #[crate::{alias}(1..=2)] struct S(u8); }}\n");
        prop_assert_eq!(source_uses_verin_macros(&priv_mac), Ok(false));
        let pub_mac = format!("pub use verin::domain as {alias};\nsample! {{ #[crate::{alias}(1..=2)] struct S(u8); }}\n");
        prop_assert_eq!(source_uses_verin_macros(&pub_mac), Ok(true));
    }

    #[test]
    fn verin_macro_forwarding_rollback_and_shadowing_hold_invariants(
        alias in ident_slug(),
    ) {
        // Local non-forwarding macro removed on exit so sibling call is scanned.
        let removed_src = format!(
            "fn a() {{ macro_rules! local_eat {{ ($x:ident) => {{ struct $x; }}; }} local_eat!(#[verin::domain(1..=2)] struct Ignored(u8);); }}\n\
             fn b() {{ local_eat!(#[verin::domain(1..=2)] struct Caught_{alias}(u8);); }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&removed_src), Ok(true));

        // Block defining a non-forwarding then forwarding macro does not hide sibling attributes.
        let flip_src = format!(
            "fn a() {{ macro_rules! flip {{ ($x:ident) => {{ struct $x; }}; }} macro_rules! flip {{ ($($t:tt)*) => {{ $($t)* }}; }} flip!(struct Clean;); }}\n\
             fn b() {{ flip!(#[verin::domain(1..=2)] struct Caught_{alias}(u8);); }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&flip_src), Ok(true));

        // Non-forwarding macro inside a block-local inline mod suppresses locally without leaking.
        let inner_mod_local_src = format!(
            "fn a() {{ mod inner {{ macro_rules! inner_eat {{ ($x:ident) => {{ struct $x; }}; }} }} inner_eat!(#[verin::domain(1..=2)] struct Ignored_{alias}(u8);); }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&inner_mod_local_src), Ok(false));
        let inner_mod_src = format!(
            "fn a() {{ mod inner {{ macro_rules! inner_eat {{ ($x:ident) => {{ struct $x; }}; }} }} inner_eat!(#[verin::domain(1..=2)] struct Ignored(u8);); }}\n\
             fn b() {{ inner_eat!(#[verin::domain(1..=2)] struct Caught_{alias}(u8);); }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&inner_mod_src), Ok(true));

        // Shadowing outer non-forwarding macro with forwarding macro catches sole inner hit.
        let shadow_hit_src = format!(
            "macro_rules! eat {{ ($x:ident) => {{ struct $x; }}; }}\n\
             fn a() {{ macro_rules! eat {{ ($($t:tt)*) => {{ $($t)* }}; }} eat!(#[verin::domain(1..=2)] struct Caught_{alias}(u8);); }}\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&shadow_hit_src), Ok(true));

        // Duplicate forwarding macro_rules stays forwarding.
        let dup_fwd_src = format!(
            "macro_rules! fwd {{ ($($t:tt)*) => {{ $($t)* }}; }}\n\
             macro_rules! fwd {{ ($($t:tt)*) => {{ $($t)* }}; }}\n\
             fwd!(#[verin::domain(1..=2)] struct Caught_{alias}(u8););\n"
        );
        prop_assert_eq!(source_uses_verin_macros(&dup_fwd_src), Ok(true));
    }
}
