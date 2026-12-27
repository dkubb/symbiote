use std::collections::BTreeSet;
use std::fs;

use super::*;

#[test]
fn whitebox_import_detector_accepts_public_api_nested_super_and_ignores_inert_contexts()
-> Result<(), String> {
    let private_items: BTreeSet<String> =
        ["priv_mod", "priv_fn"].into_iter().map(str::to_owned).collect();

    let clean = concat!(
        "use *;\n",
        "use demo::{PubA, PubB as RenamedPub};\n",
        "use demo::*;\n",
        "use ::demo::PubC;\n",
        "use std::collections::BTreeSet;\n",
        "mod external_helper;\n",
        "pub(crate) fn helper() -> demo::PubA {\n",
        "    // use super::secret; crate::secret();\n",
        "    let _s = \"use super::secret; crate::secret();\";\n",
        "    let _ = stringify!(super::secret + crate::secret + demo::priv_mod::x);\n",
        "    let _ = concat!(crate::secret);\n",
        "    let stringify = 1usize;\n",
        "    let _ = stringify + 1;\n",
        "    demo::PubA\n",
        "}\n",
        "mod nested_fn {\n",
        "    use super::*;\n",
        "    pub(super) fn ok() {\n",
        "        let _ = super::helper();\n",
        "    }\n",
        "    mod deeper {\n",
        "        use super::super::helper;\n",
        "        fn run() { let _ = super::super::helper(); }\n",
        "    }\n",
        "}\n",
        "proptest! {\n",
        "    pub(crate) fn in_macro_vis() {}\n",
        "    pub {} \n",
        "    pub fn in_macro_pub(_x: &u8) {}\n",
        "    mod macro_out_of_line;\n",
        "    mod macro_non_brace();\n",
        "    mod macro_nested {\n",
        "        use super::*;\n",
        "        use demo::PubA;\n",
        "        #[test]\n",
        "        fn ok() {\n",
        "            let _ = super::helper();\n",
        "            let _ = super::1;\n",
        "            let _ = super::super;\n",
        "            let _ = a := b;\n",
        "            let _ = demo::PubA;\n",
        "            let _ = demo::123;\n",
        "            let _ = stringify!(crate::hidden);\n",
        "            let stringify = 2;\n",
        "            let _ = stringify;\n",
        "            let _ = std::vec::Vec::<u8>::new();\n",
        "            assert_eq!((demo::PubA), demo::PubA);\n",
        "        }\n",
        "    }\n",
        "    use 123;\n",
        "    use no_semicolon\n",
        "}\n",
    );
    assert_eq!(find_whitebox_import(clean, "demo", &private_items)?, None);
    assert!(find_whitebox_import("fn broken(", "demo", &private_items).is_err());
    Ok(())
}

#[test]
fn whitebox_import_detector_catches_super_crate_private_root_and_macro_leaks() -> Result<(), String>
{
    let private_items: BTreeSet<String> =
        ["priv_mod", "priv_fn"].into_iter().map(str::to_owned).collect();

    let cases: &[(&str, &str)] = &[
        ("use super::Foo;\nuse super::Bar;\n", "super::"),
        ("use super::*;\n", "super::"),
        ("use super::Foo as F;\n", "super::"),
        ("use {std::fmt, super::Foo};\n", "super::"),
        ("use crate::Foo;\n", "crate::"),
        ("use crate::*;\n", "crate::"),
        ("use crate::Foo as F;\n", "crate::"),
        ("use demo::priv_mod::Hidden;\n", "demo::priv_mod"),
        ("use ::demo::priv_fn as pf;\n", "demo::priv_fn"),
        ("use demo::{PubA, priv_mod};\n", "demo::priv_mod"),
        ("fn f() { let _ = super::secret(); let _ = super::other(); }\n", "super::"),
        ("fn f() { let _ = crate::secret(); }\n", "crate::"),
        ("fn f() -> Vec<crate::Secret> { Vec::new() }\n", "crate::"),
        ("fn f() { let _ = demo::priv_mod::secret(); }\n", "demo::priv_mod"),
        ("mod a { use super::super::secret; fn x() {} }\nmod b {}\n", "super::super::"),
        ("mod a { fn f() { let _ = super::super::secret(); } }\n", "super::super::"),
        ("mod a { fn f() { let _ = crate::secret(); } }\n", "crate::"),
        ("crate::internal_mac!();\nother_mac!();\n", "crate::"),
        ("super::internal_mac!();\n", "super::"),
        ("proptest! { #[test] fn t() { use crate::Secret; } }\n", "crate::"),
        ("proptest! { #[test] fn t() { let _: super::Secret = x; } }\n", "super::"),
        ("proptest! { #[test] fn t() { let _ = crate::secret(); } }\n", "crate::"),
        ("proptest! { #[test] fn t() { let _ = demo::priv_mod::x(); } }\n", "demo::priv_mod"),
        ("proptest! { mod inner { fn t() { let _ = super::super::x(); } } }\n", "super::super::"),
        ("proptest! { #[test] fn t() { assert_eq!((crate::x()), 1); } }\n", "crate::"),
        (
            "fn a() { let _ = crate::one(); }\nuse crate::two;\nmod m {}\nmy_mac!(crate::three);\n",
            "crate::",
        ),
    ];

    for &(src, needle) in cases {
        let found = find_whitebox_import(src, "demo", &private_items)?;
        assert!(
            found.as_ref().is_some_and(|v| v.detail.contains(needle)),
            "expected violation containing `{needle}` for `{src}`, got `{found:?}`"
        );
    }
    Ok(())
}

#[test]
fn blackbox_unit_prop_imports_enforces_shrinking_allowlist_and_fails_closed() -> Result<(), String>
{
    let real_repo = crate::resolve_repo_root()?;
    assert_eq!(check_blackbox_unit_prop_imports(&real_repo), Ok(()));
    assert!(
        !BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST.iter().any(|p| p.starts_with("crates/symbiote-babl/")),
        "crates/symbiote-babl must have zero legacy allowlist entries"
    );

    let dir = TempDir::new("blackbox-imports")?;
    dir.write("crates/no-lib/Cargo.toml", "[package]\nname = \"no-lib\"\n")?;
    dir.write("crates/no-lib/tests/unit/ok.rs", "use std::fmt;\n")?;
    dir.write("crates/demo-pkg/Cargo.toml", "[package]\nname = \"demo-pkg\"\n")?;
    dir.write(
        "crates/demo-pkg/src/lib.rs",
        concat!(
            "mod priv_mod;\n",
            "pub mod pub_mod;\n",
            "fn priv_fn() {}\n",
            "pub fn pub_fn() {}\n",
            "struct PrivStruct;\n",
            "pub struct PubStruct;\n",
            "enum PrivEnum { A }\n",
            "pub enum PubEnum { A }\n",
            "trait PrivTrait {}\n",
            "pub trait PubTrait {}\n",
            "type PrivType = u8;\n",
            "pub type PubType = u8;\n",
            "const PRIV_CONST: u8 = 1;\n",
            "pub const PUB_CONST: u8 = 1;\n",
            "static PRIV_STATIC: u8 = 1;\n",
            "pub static PUB_STATIC: u8 = 1;\n",
            "impl PubStruct {}\n",
            "use std::fmt;\n",
            "pub use priv_mod::ReExported;\n",
            "pub use priv_mod::*;\n",
        ),
    )?;
    dir.write("crates/demo-pkg/tests/unit/README.md", "use super::ignored;\n")?;
    dir.write("crates/demo-pkg/tests/unit/clean.rs", "use demo_pkg::ReExported;\n")?;
    dir.write("crates/demo-pkg/tests/property/legacy.rs", "use super::legacy;\n")?;
    dir.write("apps/cli/Cargo.toml", "[package]\nname = \"cli\"\n")?;
    dir.write("apps/cli/src/lib.rs", "mod internal;\npub fn run() {}\n")?;
    dir.write("apps/cli/tests/unit/app_ok.rs", "use cli::run;\n")?;

    let allow = &["crates/demo-pkg/tests/property/legacy.rs"];
    assert_eq!(check_blackbox_unit_prop_imports_with(&dir.path, allow), Ok(()));

    // Unsorted or duplicate allowlist fails closed.
    assert!(check_blackbox_unit_prop_imports_with(&dir.path, &["b.rs", "a.rs"]).is_err());
    assert!(check_blackbox_unit_prop_imports_with(&dir.path, &["a.rs", "a.rs"]).is_err());

    // Unallowlisted violation fails closed.
    let unallow_err = check_blackbox_unit_prop_imports_with(&dir.path, &[])
        .err()
        .ok_or("expected unallowlisted legacy file to fail")?;
    assert!(unallow_err.contains("crates/demo-pkg/tests/property/legacy.rs"), "{unallow_err}");

    // Stale allowlist entry for a clean file fails closed without duplicating message.
    let stale_clean_err = check_blackbox_unit_prop_imports_with(
        &dir.path,
        &["crates/demo-pkg/tests/property/legacy.rs", "crates/demo-pkg/tests/unit/clean.rs"],
    )
    .err()
    .ok_or("expected stale clean allowlist entry to fail")?;
    assert!(stale_clean_err.contains("no longer contains white-box imports"), "{stale_clean_err}");

    // Stale allowlist entry for a missing file fails closed.
    let stale_missing_err = check_blackbox_unit_prop_imports_with(
        &dir.path,
        &["crates/demo-pkg/tests/property/legacy.rs", "crates/demo-pkg/tests/unit/ghost.rs"],
    )
    .err()
    .ok_or("expected missing allowlist entry to fail")?;
    assert!(stale_missing_err.contains("does not match any existing"), "{stale_missing_err}");

    // Accessing private lib root item fails closed.
    dir.write("crates/demo-pkg/tests/unit/priv_leak.rs", "use demo_pkg::priv_mod::Secret;\n")?;
    let priv_err = check_blackbox_unit_prop_imports_with(&dir.path, allow)
        .err()
        .ok_or("expected private lib root leak to fail")?;
    assert!(priv_err.contains("demo_pkg::priv_mod"), "{priv_err}");
    fs::remove_file(dir.path.join("crates/demo-pkg/tests/unit/priv_leak.rs"))
        .map_err(|e| e.to_string())?;

    // Syntax error and invalid UTF-8 in test file fail closed.
    dir.write("crates/demo-pkg/tests/unit/bad.rs", "fn broken(\n")?;
    assert!(check_blackbox_unit_prop_imports_with(&dir.path, allow).is_err());
    dir.write_bytes("crates/demo-pkg/tests/unit/bad.rs", &[0xff])?;
    assert!(check_blackbox_unit_prop_imports_with(&dir.path, allow).is_err());
    fs::remove_file(dir.path.join("crates/demo-pkg/tests/unit/bad.rs"))
        .map_err(|e| e.to_string())?;

    // Syntax error and invalid UTF-8 in src/lib.rs fail closed.
    dir.write("crates/demo-pkg/src/lib.rs", "fn broken(\n")?;
    assert!(check_blackbox_unit_prop_imports_with(&dir.path, allow).is_err());
    dir.write_bytes("crates/demo-pkg/src/lib.rs", &[0xff])?;
    assert!(check_blackbox_unit_prop_imports_with(&dir.path, allow).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let locked_crates = TempDir::new("blackbox-locked-crates")?;
        let cdir = locked_crates.path.join("crates");
        fs::create_dir_all(&cdir).map_err(|e| e.to_string())?;
        fs::set_permissions(&cdir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let res = check_blackbox_unit_prop_imports_with(&locked_crates.path, &[]);
        fs::set_permissions(&cdir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res.is_err());

        let locked_tests = TempDir::new("blackbox-locked-tests")?;
        locked_tests.write("crates/d/Cargo.toml", "[package]\nname = \"d\"\n")?;
        let udir = locked_tests.path.join("crates/d/tests/unit/locked");
        fs::create_dir_all(&udir).map_err(|e| e.to_string())?;
        fs::set_permissions(&udir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let res = check_blackbox_unit_prop_imports_with(&locked_tests.path, &[]);
        fs::set_permissions(&udir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}

#[test]
fn rejects_whitebox_imports_in_tests_common() -> Result<(), String> {
    let dir = TempDir::new("blackbox-common")?;
    dir.write("crates/demo-pkg/Cargo.toml", "[package]\nname = \"demo-pkg\"\n")?;
    dir.write("crates/demo-pkg/src/lib.rs", "mod priv_mod;\npub fn ok() {}\n")?;
    dir.write("crates/demo-pkg/tests/common/helper.rs", "use crate::priv_mod;\n")?;
    let common_err = check_blackbox_unit_prop_imports_with(&dir.path, &[])
        .err()
        .ok_or("expected white-box import in tests/common/ to fail")?;
    assert!(common_err.contains("crates/demo-pkg/tests/common/helper.rs"), "{common_err}");
    Ok(())
}
