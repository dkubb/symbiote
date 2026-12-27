use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::test_support::find_whitebox_import;
use super::{
    BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST, check_blackbox_unit_prop_imports,
    check_blackbox_unit_prop_imports_with,
};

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
            let path = base.join(format!("symbiote-prop-blackbox-{label}-{pid}-{id}"));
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

    fn remove(&self, rel: &str) -> Result<(), TestCaseError> {
        fs::remove_file(self.path.join(rel))
            .map_err(|err| TestCaseError::fail(format!("remove_file failed: {err}")))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn ident_strategy() -> impl Strategy<Value = String> {
    "[a-z]{3,6}".prop_map(|s| format!("id_{s}"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn super_depth_and_crate_or_private_root_paths_classify_precisely(
        item in ident_strategy(),
        depth in 0usize..=2,
        super_hops in 1usize..=3,
        in_macro in any::<bool>(),
    ) {
        let private_items: BTreeSet<String> =
            ["priv_mod", "priv_fn"].into_iter().map(str::to_owned).collect();

        let prefix = "super::".repeat(super_hops);
        let stmt = if in_macro {
            format!("proptest! {{ #[test] fn t() {{ let _ = {prefix}{item}(); }} }}")
        } else {
            format!("use {prefix}{item};")
        };
        let mut src = stmt;
        for d in 0..depth {
            src = format!("mod m{d} {{ {src} }}");
        }
        let res = find_whitebox_import(&src, "demo", &private_items)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(res.is_some(), super_hops > depth);

        let clean_src = format!(
            concat!(
                "use *;\n",
                "use demo::{{{item}, {item} as Alias}};\n",
                "use demo::*;\n",
                "use ::demo::{item};\n",
                "mod ext_mod;\n",
                "pub(crate) fn helper() {{ let _ = stringify!(crate::{item}); let _ = concat!(super::{item}); }}\n",
                "mod inner {{\n",
                "    use super::*;\n",
                "    pub(super) fn ok() {{ let _ = super::helper(); }}\n",
                "}}\n",
                "proptest! {{\n",
                "    pub(crate) fn mp() {{}}\n",
                "    pub {{}}\n",
                "    pub fn mp2(_x: &u8) {{}}\n",
                "    mod mout;\n",
                "    mod mnonbrace();\n",
                "    mod minner {{\n",
                "        use super::*;\n",
                "        use demo::{item};\n",
                "        fn ok() {{\n",
                "            let _ = super::helper();\n",
                "            let _ = super::1;\n",
                "            let _ = super::super;\n",
                "            let _ = a := b;\n",
                "            let _ = demo::{item};\n",
                "            let _ = demo::123;\n",
                "            let _ = stringify!(crate::{item});\n",
                "            let stringify = 1;\n",
                "            let _ = stringify;\n",
                "            assert_eq!((demo::{item}), demo::{item});\n",
                "        }}\n",
                "    }}\n",
                "    use 123;\n",
                "    use no_semi\n",
                "}}\n",
            ),
            item = item
        );
        prop_assert_eq!(
            find_whitebox_import(&clean_src, "demo", &private_items).map_err(TestCaseError::fail)?,
            None
        );

        let bad_cases = [
            format!("use crate::{item};\nuse crate::{item};\n"),
            "use crate::*;\n".to_owned(),
            format!("use crate::{item} as Alias;\n"),
            format!("use {{std::fmt, crate::{item}}};\n"),
            "use super::*;\n".to_owned(),
            format!("use demo::priv_mod::{item};\n"),
            "use ::demo::priv_fn as pf;\n".to_owned(),
            format!("fn f() {{ let _ = crate::{item}(); let _ = super::{item}(); }}\n"),
            format!("fn f() -> Vec<crate::{item}> {{ Vec::new() }}\n"),
            format!("fn f() {{ let _ = demo::priv_mod::{item}(); }}\n"),
            format!("mod a {{ use super::super::{item}; fn tail() {{}} }}\nmod b {{}}\n"),
            format!("crate::{item}!();\nother_mac!();\n"),
            format!("proptest! {{ fn t() {{ use crate::{item}; }} }}\n"),
            format!("proptest! {{ fn t() {{ let _ = crate::{item}(); }} }}\n"),
            format!("proptest! {{ fn t() {{ let _ = demo::priv_mod::{item}(); }} }}\n"),
            format!("proptest! {{ mod m {{ fn t() {{ let _ = super::super::{item}(); }} }} }}\n"),
            format!("proptest! {{ fn t() {{ assert_eq!((crate::{item}()), 1); }} }}\n"),
            format!("fn a() {{ let _ = crate::{item}(); }}\nuse crate::b;\nmod m {{}}\nmac!(crate::c);\n"),
        ];
        for bad in bad_cases {
            let found = find_whitebox_import(&bad, "demo", &private_items)
                .map_err(TestCaseError::fail)?;
            prop_assert!(found.is_some(), "expected violation in `{bad}`");
        }
        prop_assert!(find_whitebox_import("fn broken(", "demo", &private_items).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1))]

    #[test]
    fn live_workspace_passes_blackbox_import_check_with_zero_babl_allowlist_entries(
        idx in 0usize..BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST.len(),
    ) {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let Some(repo_root) = manifest_dir.parent() else {
            return Err(TestCaseError::fail("xtask manifest dir missing parent"));
        };
        prop_assert_eq!(check_blackbox_unit_prop_imports(repo_root), Ok(()));
        prop_assert!(!BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST[idx].starts_with("crates/symbiote-babl/"));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn repo_blackbox_import_check_enforces_shrinking_allowlist_and_fails_closed(
        pkg in ident_strategy(),
    ) {
        let dir = PropTempDir::new("repo")?;
        dir.write("crates/no-lib/Cargo.toml", "[package]\nname = \"no-lib\"\n")?;
        dir.write("crates/no-lib/tests/unit/ok.rs", "use std::fmt;\n")?;
        let pkg_dir = format!("crates/{pkg}");
        dir.write(&format!("{pkg_dir}/Cargo.toml"), &format!("[package]\nname = \"{pkg}\"\n"))?;
        dir.write(
            &format!("{pkg_dir}/src/lib.rs"),
            concat!(
                "mod priv_mod;\n",
                "pub mod pub_mod;\n",
                "fn priv_fn() {}\n",
                "pub fn pub_fn() {}\n",
                "struct PrivS;\n",
                "pub struct PubS;\n",
                "enum PrivE { A }\n",
                "pub enum PubE { A }\n",
                "trait PrivT {}\n",
                "pub trait PubT {}\n",
                "type PrivTy = u8;\n",
                "pub type PubTy = u8;\n",
                "const PRIV_C: u8 = 1;\n",
                "pub const PUB_C: u8 = 1;\n",
                "static PRIV_ST: u8 = 1;\n",
                "pub static PUB_ST: u8 = 1;\n",
                "impl PubS {}\n",
                "use std::fmt;\n",
                "pub use priv_mod::Exported;\n",
                "pub use priv_mod::*;\n",
            ),
        )?;
        dir.write(&format!("{pkg_dir}/tests/unit/README.md"), "use super::ignored;\n")?;
        let clean_rel = format!("{pkg_dir}/tests/unit/clean.rs");
        let legacy_rel = format!("{pkg_dir}/tests/property/legacy.rs");
        let ghost_rel = format!("{pkg_dir}/tests/unit/ghost.rs");
        dir.write(&clean_rel, &format!("use {pkg}::Exported;\n"))?;
        dir.write(&legacy_rel, "use super::legacy;\n")?;
        dir.write("apps/cli/Cargo.toml", "[package]\nname = \"cli\"\n")?;
        dir.write("apps/cli/src/lib.rs", "mod internal;\npub fn run() {}\n")?;
        dir.write("apps/cli/tests/unit/ok.rs", "use cli::run;\n")?;

        let allow = [legacy_rel.as_str()];
        prop_assert_eq!(check_blackbox_unit_prop_imports_with(&dir.path, &allow), Ok(()));
        prop_assert!(check_blackbox_unit_prop_imports_with(&dir.path, &["z.rs", "a.rs"]).is_err());
        prop_assert!(check_blackbox_unit_prop_imports_with(&dir.path, &["a.rs", "a.rs"]).is_err());
        prop_assert!(check_blackbox_unit_prop_imports_with(&dir.path, &[]).is_err());
        prop_assert!(
            check_blackbox_unit_prop_imports_with(
                &dir.path,
                &[legacy_rel.as_str(), clean_rel.as_str()]
            )
            .is_err()
        );
        prop_assert!(
            check_blackbox_unit_prop_imports_with(
                &dir.path,
                &[legacy_rel.as_str(), ghost_rel.as_str()]
            )
            .is_err()
        );

        let common_rel = format!("{pkg_dir}/tests/common/helper.rs");
        dir.write(&common_rel, "use crate::priv_mod;\n")?;
        prop_assert!(check_blackbox_unit_prop_imports_with(&dir.path, &allow).is_err());
        dir.remove(&common_rel)?;

        let bad_rel = format!("{pkg_dir}/tests/unit/bad.rs");
        dir.write(&bad_rel, "fn broken(\n")?;
        prop_assert!(check_blackbox_unit_prop_imports_with(&dir.path, &allow).is_err());
        dir.write_bytes(&bad_rel, &[0xff])?;
        prop_assert!(check_blackbox_unit_prop_imports_with(&dir.path, &allow).is_err());
        dir.remove(&bad_rel)?;

        dir.write(&format!("{pkg_dir}/src/lib.rs"), "fn broken(\n")?;
        prop_assert!(check_blackbox_unit_prop_imports_with(&dir.path, &allow).is_err());
        dir.write_bytes(&format!("{pkg_dir}/src/lib.rs"), &[0xff])?;
        prop_assert!(check_blackbox_unit_prop_imports_with(&dir.path, &allow).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked_crates = PropTempDir::new("locked-c")?;
            let cdir = locked_crates.path.join("crates");
            fs::create_dir_all(&cdir).map_err(|e| TestCaseError::fail(e.to_string()))?;
            fs::set_permissions(&cdir, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let err_c = check_blackbox_unit_prop_imports_with(&locked_crates.path, &[]).is_err();
            drop(fs::set_permissions(&cdir, fs::Permissions::from_mode(0o755)));
            prop_assert!(err_c);

            let locked_tests = PropTempDir::new("locked-t")?;
            locked_tests.write("crates/d/Cargo.toml", "[package]\nname = \"d\"\n")?;
            let udir = locked_tests.path.join("crates/d/tests/unit/locked");
            fs::create_dir_all(&udir).map_err(|e| TestCaseError::fail(e.to_string()))?;
            fs::set_permissions(&udir, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let err_t = check_blackbox_unit_prop_imports_with(&locked_tests.path, &[]).is_err();
            drop(fs::set_permissions(&udir, fs::Permissions::from_mode(0o755)));
            prop_assert!(err_t);
        }
    }
}
