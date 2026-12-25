use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    check_external_test_layout, check_proptest_module_isolation, check_tests_before_proptests,
    check_tests_before_proptests_in_source,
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
            let path = base.join(format!("symbiote-prop-layout-{label}-{pid}-{id}"));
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

fn mod_ident() -> impl Strategy<Value = String> {
    "[a-z]{3,6}".prop_map(|s| format!("m_{s}"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn tests_before_proptests_ordering_holds_at_file_mod_and_block_levels(
        other in mod_ident(),
        reversed in any::<bool>(),
        scope in 0u8..3,
    ) {
        let pair = if reversed {
            "mod proptests {}\nmod proptests {}\nmod tests {}"
        } else {
            "mod tests {}\nmod proptests {}"
        };
        let src = match scope {
            0 => format!("mod {other} {{}}\n{pair}\nmod tail {{}}\n"),
            1 => format!("mod {other} {{\n{pair}\n}}\nmod tail;\n"),
            _ => format!("fn f() {{\n    mod {other} {{}}\n    {pair}\n    let _ = 1;\n}}\n"),
        };
        let violation = check_tests_before_proptests_in_source(&src)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(violation.is_some(), reversed);
        if let Some((prop_line, test_line)) = violation {
            prop_assert!(prop_line < test_line);
        }

        let nested_short_circuit = format!(
            "mod {other} {{ mod proptests {{}} mod tests {{}} }} mod after {{}}\n"
        );
        prop_assert_eq!(
            check_tests_before_proptests_in_source(&nested_short_circuit),
            Ok(Some((1, 1)))
        );

        let block_short_circuit =
            "fn b() { { mod proptests {} mod tests {} } let _ = 1; }\n";
        prop_assert_eq!(
            check_tests_before_proptests_in_source(block_short_circuit),
            Ok(Some((1, 1)))
        );

        let syntax_err = check_tests_before_proptests_in_source("mod broken {").is_err();
        prop_assert!(syntax_err);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn repo_tests_before_proptests_scans_crates_and_apps_and_fails_closed(pkg in mod_ident()) {
        let dir = PropTempDir::new("order")?;
        dir.write(&format!("crates/{pkg}/README.md"), "mod proptests {} mod tests {}\n")?;
        dir.write(&format!("crates/{pkg}/src/lib.rs"), "mod tests;\nmod proptests;\n")?;
        dir.write("apps/cli/src/main.rs", "mod tests {}\nmod proptests {}\n")?;
        prop_assert_eq!(check_tests_before_proptests(&dir.path), Ok(()));

        dir.write("apps/cli/src/main.rs", "mod proptests {}\nmod tests {}\n")?;
        let rev_err = check_tests_before_proptests(&dir.path).is_err();
        prop_assert!(rev_err);

        dir.write("apps/cli/src/main.rs", "mod broken {\n")?;
        let parse_err = check_tests_before_proptests(&dir.path).is_err();
        prop_assert!(parse_err);

        dir.write_bytes("apps/cli/src/main.rs", &[0xff])?;
        let utf8_err = check_tests_before_proptests(&dir.path).is_err();
        prop_assert!(utf8_err);

        let file_crates = PropTempDir::new("order-file-crates")?;
        file_crates.write("crates", "not a dir")?;
        let io_err = check_tests_before_proptests(&file_crates.path).is_err();
        prop_assert!(io_err);
    }

    #[test]
    fn external_test_layout_enforces_rules_and_fails_closed_on_errors(
        pkg in mod_ident(),
        use_relative_prefix in any::<bool>(),
    ) {
        let dir = PropTempDir::new("ext")?;
        dir.write("crates/README.md", "top-level non-dir\n")?;
        dir.write("crates/no-src/Cargo.toml", "[package]\nname = \"no-src\"\n")?;
        dir.write(&format!("crates/{pkg}/src/README.md"), "ignored\n")?;
        dir.write(
            &format!("crates/{pkg}/src/lib.rs"),
            concat!(
                "mod inline_non_test {}\n",
                "mod bare_out_of_line;\n",
                "#[path = \"helper.rs\"] mod helper;\n",
                "#[core::cfg(test)] #[cfg] #[allow(dead_code)] #[cfg(all(unix))]\n",
                "#[path = \"../tests/unit/lib.rs\"] mod tests;\n",
                "#[cfg(test)] #[path = \"../tests/property/lib.rs\"] mod proptests;\n",
            ),
        )?;
        dir.write(&format!("crates/{pkg}/tests/README.md"), "ignored\n")?;
        dir.write(&format!("crates/{pkg}/tests/unit/lib.rs"), "")?;
        dir.write("xtask/src/lib.rs", "pub fn ok() {}\n")?;
        prop_assert_eq!(check_external_test_layout(&dir.path), Ok(()));

        let path_str = if use_relative_prefix { "../tests/unit/b.rs" } else { "tests/unit/b.rs" };
        let bad_cfg_rel = format!("crates/{pkg}/src/bad_cfg.rs");
        dir.write(
            &bad_cfg_rel,
            &format!("#[cfg(all(test, unix))]\n#[path = \"{path_str}\"]\nmod tests;\n"),
        )?;
        let cfg_err = check_external_test_layout(&dir.path).is_err();
        prop_assert!(cfg_err);
        dir.remove(&bad_cfg_rel)?;

        let bad_inline_rel = format!("crates/{pkg}/src/bad_inline.rs");
        dir.write(&bad_inline_rel, "mod tests {} mod tests {}\n")?;
        let inline_err = check_external_test_layout(&dir.path).is_err();
        prop_assert!(inline_err);
        dir.remove(&bad_inline_rel)?;

        let flat_rel = format!("crates/{pkg}/tests/flat.rs");
        dir.write(&flat_rel, "")?;
        let flat_err = check_external_test_layout(&dir.path).is_err();
        prop_assert!(flat_err);
        dir.remove(&flat_rel)?;

        dir.write(&format!("crates/{pkg}/src/bad.rs"), "mod broken {\n")?;
        let parse_err = check_external_test_layout(&dir.path).is_err();
        prop_assert!(parse_err);
        dir.write_bytes(&format!("crates/{pkg}/src/bad.rs"), &[0xff])?;
        let utf8_err = check_external_test_layout(&dir.path).is_err();
        prop_assert!(utf8_err);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            for subdir in ["crates", "crates/d/src/locked", "crates/d/tests"] {
                let locked = PropTempDir::new("ext-locked")?;
                let target = locked.path.join(subdir);
                fs::create_dir_all(&target).map_err(|e| TestCaseError::fail(e.to_string()))?;
                fs::set_permissions(&target, fs::Permissions::from_mode(0o000))
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                let res_err = check_external_test_layout(&locked.path).is_err();
                drop(fs::set_permissions(&target, fs::Permissions::from_mode(0o755)));
                prop_assert!(res_err);
            }
        }
    }

    #[test]
    fn proptest_module_isolation_enforces_partitioning_and_fails_closed(
        pkg in mod_ident(),
        wrong_name in mod_ident(),
    ) {
        let dir = PropTempDir::new("iso")?;
        dir.write(&format!("crates/{pkg}/README.md"), "proptest! {}\n")?;
        dir.write(
            &format!("crates/{pkg}/src/lib.rs"),
            concat!(
                "mod plain;\n",
                "#[path = \"helper.rs\"] mod helper;\n",
                "#[path = \"../tests/unit/lib.rs\"] mod tests;\n",
                "#[path = \"../tests/property/lib.rs\"] mod proptests;\n",
                "fn ok() { println!(\"hi\"); }\n",
            ),
        )?;
        dir.write(&format!("crates/{pkg}/tests/unit/lib.rs"), "mod h { fn ok() {} }\n")?;
        dir.write(
            &format!("crates/{pkg}/tests/property/lib.rs"),
            "proptest! { #[test] fn p(_x in 0..1u8) {} }\n",
        )?;
        dir.write(
            &format!("crates/{pkg}/tests/integration/s.rs"),
            "mod proptests { proptest! { #[test] fn p(_x in 0..1u8) {} } }\n",
        )?;
        dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
        dir.write("xtask/tests/property/d.rs", "proptest! { #[test] fn p(_x in 0..1u8) {} }\n")?;
        prop_assert_eq!(check_proptest_module_isolation(&dir.path), Ok(()));

        let p1 = format!("crates/{pkg}/src/p1.rs");
        dir.write(
            &p1,
            &format!("#[path = \"../tests/property/a.rs\"] mod {wrong_name}; mod second;\n"),
        )?;
        let e1 = check_proptest_module_isolation(&dir.path).is_err();
        prop_assert!(e1);
        dir.remove(&p1)?;

        let p2 = format!("crates/{pkg}/src/p2.rs");
        dir.write(&p2, "#[path = \"../tests/unit/a.rs\"] mod proptests;\n")?;
        let e2 = check_proptest_module_isolation(&dir.path).is_err();
        prop_assert!(e2);
        dir.remove(&p2)?;

        let p3 = format!("crates/{pkg}/tests/unit/p3.rs");
        dir.write(&p3, "mod proptests { proptest! { #[test] fn p(_x in 0..1u8) {} } }\n")?;
        let e3 = check_proptest_module_isolation(&dir.path).is_err();
        prop_assert!(e3);
        dir.remove(&p3)?;

        let p4 = format!("crates/{pkg}/tests/integration/p4.rs");
        dir.write(
            &p4,
            "proptest! { #[test] fn a(_x in 0..1u8) {} }\nproptest::proptest! { #[test] fn b(_x in 0..1u8) {} }\n",
        )?;
        let e4 = check_proptest_module_isolation(&dir.path).is_err();
        prop_assert!(e4);
        dir.remove(&p4)?;

        dir.write(&format!("crates/{pkg}/src/bad.rs"), "mod broken {\n")?;
        let e5 = check_proptest_module_isolation(&dir.path).is_err();
        prop_assert!(e5);
        dir.write_bytes(&format!("crates/{pkg}/src/bad.rs"), &[0xff])?;
        let e6 = check_proptest_module_isolation(&dir.path).is_err();
        prop_assert!(e6);

        let file_root = PropTempDir::new("iso-file")?;
        file_root.write("crates", "not a dir")?;
        let e7 = check_proptest_module_isolation(&file_root.path).is_err();
        prop_assert!(e7);
    }
}
