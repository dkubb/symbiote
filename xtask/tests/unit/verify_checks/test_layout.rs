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
