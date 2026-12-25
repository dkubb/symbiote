use super::*;

#[test]
fn tests_before_proptests_accepts_valid_layouts_and_ignores_literals() -> Result<(), String> {
    let valid_top_level = "\
fn f<'a>(s: &'a str) -> char {
    let _ = \"mod proptests {} mod tests {}\";
    let _ = r#\"mod proptests {} mod tests {}\"#;
    // mod proptests {} mod tests {}
    /* nested /* mod proptests {} */ mod tests {} */
    '{'
}
#[cfg(test)]
mod tests {}
#[cfg(test)]
mod proptests {}
";
    assert_eq!(check_tests_before_proptests_in_source(valid_top_level)?, None);

    let sibling_modules = "\
mod alpha {
    mod tests {}
    mod proptests {}
}
mod beta {
    mod tests {}
    mod proptests {}
}
";
    assert_eq!(check_tests_before_proptests_in_source(sibling_modules)?, None);

    let nested_different_levels = "\
mod proptests {
    mod tests {}
}
";
    assert_eq!(check_tests_before_proptests_in_source(nested_different_levels)?, None);
    assert_eq!(check_tests_before_proptests_in_source("mod tests; mod proptests;")?, None);
    assert_eq!(check_tests_before_proptests_in_source("mod proptests {}")?, None);
    Ok(())
}

#[test]
fn tests_before_proptests_rejects_reversed_order_at_same_lexical_level() -> Result<(), String> {
    let reversed_top = "\
#[cfg(test)]
mod proptests {}

#[cfg(test)]
mod tests {}
";
    assert_eq!(check_tests_before_proptests_in_source(reversed_top)?, Some((2, 5)));

    let reversed_nested = "\
mod inner {
    mod proptests {}
    mod tests {}
}
";
    assert_eq!(check_tests_before_proptests_in_source(reversed_nested)?, Some((2, 3)));

    let reversed_same_line = "mod proptests {} mod tests {}";
    assert_eq!(check_tests_before_proptests_in_source(reversed_same_line)?, Some((1, 1)));

    let reversed_external = "mod proptests;\nmod tests;\n";
    assert_eq!(check_tests_before_proptests_in_source(reversed_external)?, Some((1, 2)));

    let reversed_in_fn = "fn f() {\n    mod proptests {}\n    mod tests {}\n}\n";
    assert_eq!(check_tests_before_proptests_in_source(reversed_in_fn)?, Some((2, 3)));

    assert!(check_tests_before_proptests_in_source("mod broken {").is_err());
    Ok(())
}

#[test]
fn tests_before_proptests_scans_crates_and_apps_trees() -> Result<(), String> {
    let dir = TempDir::new("mod-order")?;
    dir.write("crates/demo/src/lib.rs", "mod tests {}\nmod proptests {}\n")?;
    dir.write("apps/cli/src/main.rs", "mod tests {}\nmod proptests {}\n")?;
    assert_eq!(check_tests_before_proptests(&dir.path), Ok(()));

    dir.write("apps/cli/src/main.rs", "mod proptests {}\nmod tests {}\n")?;
    assert!(check_tests_before_proptests(&dir.path).is_err());

    Ok(())
}

#[test]
fn external_test_layout_rejects_inline_test_mods_combined_cfg_and_flat_tests() -> Result<(), String>
{
    let dir = TempDir::new("external-test-layout")?;
    dir.write(
        "crates/demo/src/lib.rs",
        concat!(
            "pub fn f() -> u8 { 1 }\n",
            "#[cfg(test)]\n",
            "#[path = \"../tests/unit/lib.rs\"]\n",
            "mod tests;\n",
            "#[cfg(test)]\n",
            "#[cfg(feature = \"proptest\")]\n",
            "#[path = \"../tests/property/lib.rs\"]\n",
            "mod proptests;\n",
        ),
    )?;
    dir.write("crates/demo/tests/unit/lib.rs", "#[test] fn ok() {}\n")?;
    dir.write("crates/demo/tests/property/lib.rs", "")?;
    dir.write("crates/demo/tests/integration/scenarios.rs", "")?;
    assert_eq!(super::check_external_test_layout(&dir.path), Ok(()));

    // Inline `mod tests { ... }` in `src/` fails.
    dir.write("crates/demo/src/bad.rs", "#[cfg(test)]\nmod tests { #[test] fn x() {} }\n")?;
    let inline_err = super::check_external_test_layout(&dir.path)
        .err()
        .ok_or("expected inline mod tests to fail")?;
    assert!(inline_err.contains("inline `mod tests"), "unexpected error: {inline_err}");
    fs::remove_file(dir.path.join("crates/demo/src/bad.rs"))
        .map_err(|err| format!("cleanup failed: {err}"))?;

    // Combined `#[cfg(all(test, ...))]` on `#[path = "../tests/..."]` fails.
    dir.write(
        "crates/demo/src/bad_cfg.rs",
        "#[cfg(all(test, feature = \"serde\"))]\n#[path = \"../tests/unit/bad_cfg.rs\"]\nmod tests;\n",
    )?;
    let cfg_err = super::check_external_test_layout(&dir.path)
        .err()
        .ok_or("expected combined cfg(all(test, ...)) to fail")?;
    assert!(cfg_err.contains("cfg(all(test"), "unexpected error: {cfg_err}");
    fs::remove_file(dir.path.join("crates/demo/src/bad_cfg.rs"))
        .map_err(|err| format!("cleanup failed: {err}"))?;

    // Flat `tests/*.rs` file fails.
    dir.write("crates/demo/tests/flat.rs", "")?;
    let flat_err = super::check_external_test_layout(&dir.path)
        .err()
        .ok_or("expected flat tests/*.rs to fail")?;
    assert!(flat_err.contains("flat integration test"), "unexpected error: {flat_err}");

    Ok(())
}

#[test]
fn test_layout_checks_cover_nested_block_order_xtask_attrs_and_io_errors() -> Result<(), String> {
    // Module ordering edge cases: nested violation before sibling item/stmt,
    // duplicate proptests, and valid mod order inside blocks.
    assert_eq!(
        check_tests_before_proptests_in_source(
            "mod inner { mod proptests {} mod proptests {} mod tests {} } mod after {}"
        )?,
        Some((1, 1))
    );
    assert_eq!(
        check_tests_before_proptests_in_source(
            "fn ok() { mod other {} mod tests {} mod proptests {} }\n"
        )?,
        None
    );
    assert_eq!(
        check_tests_before_proptests_in_source(
            "fn bad() { { mod proptests {} mod proptests {} mod tests {} } let _ = 1; }\n"
        )?,
        Some((1, 1))
    );

    // check_tests_before_proptests: non-.rs file, invalid UTF-8, syntax error, and collect_files error.
    let order_dir = TempDir::new("mod-order-edges")?;
    order_dir.write("crates/demo/README.md", "mod proptests {} mod tests {}\n")?;
    order_dir.write("crates/demo/src/lib.rs", "mod tests {}\nmod proptests {}\n")?;
    assert_eq!(check_tests_before_proptests(&order_dir.path), Ok(()));

    order_dir.write("crates/demo/src/bad.rs", "mod broken {\n")?;
    assert!(check_tests_before_proptests(&order_dir.path).is_err());

    order_dir.write_bytes("crates/demo/src/bad.rs", &[0xff])?;
    assert!(check_tests_before_proptests(&order_dir.path).is_err());

    let file_crates = TempDir::new("mod-order-file-crates")?;
    file_crates.write("crates", "not a dir")?;
    assert!(check_tests_before_proptests(&file_crates.path).is_err());

    // check_external_test_layout: top-level non-dir under crates/, package without src/ or tests/,
    // xtask/ dir, non-.rs files in src/ and tests/, non-test #[path] mods, bare #[cfg],
    // multi-segment #[core::cfg(...)], `tests/` prefix path, duplicate inline violations,
    // syntax error, and invalid UTF-8.
    let ext_dir = TempDir::new("ext-layout-edges")?;
    ext_dir.write("crates/README.md", "top-level non-dir\n")?;
    ext_dir.write("crates/no-src/Cargo.toml", "[package]\nname = \"no-src\"\n")?;
    ext_dir.write("crates/demo/src/README.md", "ignored non-rs\n")?;
    ext_dir.write(
        "crates/demo/src/lib.rs",
        concat!(
            "mod inline_non_test {}\n",
            "mod bare_out_of_line;\n",
            "#[path = \"helper.rs\"]\n",
            "mod helper;\n",
            "#[core::cfg(test)]\n",
            "#[cfg]\n",
            "#[allow(dead_code)]\n",
            "#[path = \"tests/unit/ok.rs\"]\n",
            "mod ok_tests;\n",
        ),
    )?;
    ext_dir.write("crates/demo/tests/README.md", "ignored non-rs in tests/\n")?;
    ext_dir.write("xtask/src/lib.rs", "pub fn ok() {}\n")?;
    assert_eq!(check_external_test_layout(&ext_dir.path), Ok(()));

    // Combined cfg(all(test, ...)) with `tests/` prefix (starts_with("tests/")).
    ext_dir.write(
        "crates/demo/src/bad_prefix.rs",
        "#[cfg(all(test, unix))]\n#[path = \"tests/unit/bad.rs\"]\nmod tests;\n",
    )?;
    assert!(check_external_test_layout(&ext_dir.path).is_err());

    // Multiple inline `mod tests` hits early-return guard in visit_item_mod.
    ext_dir.write("crates/demo/src/bad_prefix.rs", "mod tests {} mod tests {}\n")?;
    assert!(check_external_test_layout(&ext_dir.path).is_err());

    // Syntax error and invalid UTF-8 fail closed.
    ext_dir.write("crates/demo/src/bad_prefix.rs", "mod broken {\n")?;
    assert!(check_external_test_layout(&ext_dir.path).is_err());

    ext_dir.write_bytes("crates/demo/src/bad_prefix.rs", &[0xff])?;
    assert!(check_external_test_layout(&ext_dir.path).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Unreadable crates/ dir hits fs::read_dir(&dir) error.
        let locked_crates = TempDir::new("ext-layout-locked-crates")?;
        let cdir = locked_crates.path.join("crates");
        fs::create_dir_all(&cdir).map_err(|err| err.to_string())?;
        fs::set_permissions(&cdir, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_external_test_layout(&locked_crates.path);
        fs::set_permissions(&cdir, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());

        // Unreadable subdir under src/ hits collect_files(&src_dir) error.
        let locked_src = TempDir::new("ext-layout-locked-src")?;
        let sdir = locked_src.path.join("crates/demo/src/locked");
        fs::create_dir_all(&sdir).map_err(|err| err.to_string())?;
        fs::set_permissions(&sdir, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_external_test_layout(&locked_src.path);
        fs::set_permissions(&sdir, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());

        // Unreadable tests/ dir hits fs::read_dir(&tests_dir) error.
        let locked_tests = TempDir::new("ext-layout-locked-tests")?;
        let tdir = locked_tests.path.join("crates/demo/tests");
        fs::create_dir_all(&tdir).map_err(|err| err.to_string())?;
        fs::set_permissions(&tdir, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_external_test_layout(&locked_tests.path);
        fs::set_permissions(&tdir, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}

#[test]
fn proptest_module_isolation_accepts_valid_layouts_and_rejects_leaks() -> Result<(), String> {
    let dir = TempDir::new("proptest-isolation")?;
    dir.write("crates/demo/README.md", "proptest! { ignored }\n")?;
    dir.write(
        "crates/demo/src/lib.rs",
        concat!(
            "mod plain_out_of_line;\n",
            "#[path = \"helper.rs\"]\n",
            "mod helper;\n",
            "#[cfg(test)]\n",
            "#[path = \"../tests/unit/lib.rs\"]\n",
            "mod tests;\n",
            "#[cfg(test)]\n",
            "#[path = \"../tests/property/lib.rs\"]\n",
            "mod proptests;\n",
            "fn ok() { println!(\"hi\"); }\n",
        ),
    )?;
    dir.write("crates/demo/tests/unit/lib.rs", "mod helper { #[test] fn ok() { vec![1]; } }\n")?;
    dir.write(
        "crates/demo/tests/property/lib.rs",
        "proptest! { #[test] fn p(_x in 0..1u8) {} }\n",
    )?;
    dir.write(
        "crates/demo/tests/integration/scenarios.rs",
        "mod proptests { proptest! { #[test] fn p(_x in 0..1u8) {} } }\n",
    )?;
    dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
    dir.write("xtask/tests/property/domain.rs", "proptest! { #[test] fn p(_x in 0..1u8) {} }\n")?;
    assert_eq!(check_proptest_module_isolation(&dir.path), Ok(()));

    // Out-of-line `#[path = "../tests/property/..."]` with wrong module name fails (and short-circuits second mod).
    dir.write(
        "crates/demo/src/bad_prop_mod.rs",
        "#[path = \"../tests/property/a.rs\"]\nmod wrong_name;\nmod second;\n",
    )?;
    let err = check_proptest_module_isolation(&dir.path)
        .err()
        .ok_or("expected non-proptests property module name to fail")?;
    assert!(err.contains("declare it as `mod proptests;`"), "unexpected error: {err}");
    fs::remove_file(dir.path.join("crates/demo/src/bad_prop_mod.rs"))
        .map_err(|e| format!("cleanup failed: {e}"))?;

    // Out-of-line `#[path = "../tests/unit/..."]` named `mod proptests;` fails.
    dir.write(
        "crates/demo/src/bad_unit_mod.rs",
        "#[path = \"../tests/unit/a.rs\"]\nmod proptests;\n",
    )?;
    let err = check_proptest_module_isolation(&dir.path)
        .err()
        .ok_or("expected unit module named proptests to fail")?;
    assert!(err.contains("unit test modules must not use `mod proptests`"), "unexpected: {err}");
    fs::remove_file(dir.path.join("crates/demo/src/bad_unit_mod.rs"))
        .map_err(|e| format!("cleanup failed: {e}"))?;

    // Inline `mod proptests { ... }` inside `tests/unit/` fails.
    dir.write(
        "crates/demo/tests/unit/bad_prop.rs",
        "mod proptests { proptest! { #[test] fn p(_x in 0..1u8) {} } }\n",
    )?;
    let err = check_proptest_module_isolation(&dir.path)
        .err()
        .ok_or("expected mod proptests in tests/unit/ to fail")?;
    assert!(err.contains("violates per-suite test isolation"), "unexpected: {err}");
    fs::remove_file(dir.path.join("crates/demo/tests/unit/bad_prop.rs"))
        .map_err(|e| format!("cleanup failed: {e}"))?;

    // Bare `proptest!` outside `tests/property/` and outside `mod proptests` fails (and short-circuits second macro).
    dir.write(
        "crates/demo/tests/integration/bare_prop.rs",
        "proptest! { #[test] fn a(_x in 0..1u8) {} }\nproptest::proptest! { #[test] fn b(_x in 0..1u8) {} }\n",
    )?;
    let err = check_proptest_module_isolation(&dir.path)
        .err()
        .ok_or("expected bare proptest! in integration test to fail")?;
    assert!(
        err.contains("must live under `tests/property/` or inside `mod proptests"),
        "unexpected: {err}"
    );
    fs::remove_file(dir.path.join("crates/demo/tests/integration/bare_prop.rs"))
        .map_err(|e| format!("cleanup failed: {e}"))?;

    // Syntax error and invalid UTF-8 fail closed.
    dir.write("crates/demo/src/broken.rs", "mod broken {\n")?;
    assert!(check_proptest_module_isolation(&dir.path).is_err());

    dir.write_bytes("crates/demo/src/broken.rs", &[0xff])?;
    assert!(check_proptest_module_isolation(&dir.path).is_err());

    // collect_files error when root is a file fails closed.
    let file_root = TempDir::new("proptest-isolation-file-root")?;
    file_root.write("crates", "not a dir")?;
    assert!(check_proptest_module_isolation(&file_root.path).is_err());

    Ok(())
}
