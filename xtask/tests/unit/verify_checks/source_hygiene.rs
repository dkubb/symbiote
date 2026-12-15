use super::*;

#[test]
fn personal_path_detector_matches_user_home_prefixes_only() {
    let mac_path = concat!("let p = \"", "/", "Users", "/alice/project\";");
    let linux_path = concat!("let p = \"", "/", "home", "/bob/project\";");

    assert_eq!(find_personal_path_in_line(mac_path), Some(concat!("/", "Users", "/")));
    assert_eq!(find_personal_path_in_line(linux_path), Some(concat!("/", "home", "/")));
    assert_eq!(find_personal_path_in_line("let p = \"/usr/local/bin/rti\";"), None);
    assert_eq!(find_personal_path_in_line("let p = \"../relative/path\";"), None);
    assert_eq!(find_personal_path_in_line("export RTI_BIN=\"${RTI_BIN:-rti}\""), None);
}

#[test]
fn personal_path_check_rejects_leaks_across_all_checked_roots() -> Result<(), String> {
    let dir = TempDir::new("personal-paths")?;
    dir.write("crates/demo/src/lib.rs", "pub const BIN: &str = \"rti\";\n")?;
    dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
    dir.write("spec/features/demo.feature", "Feature: Demo\n")?;
    dir.write("xtask/src/main.rs", "fn main() {}\n")?;
    assert_eq!(check_no_personal_paths(&dir.path), Ok(()));

    let mac_leak = concat!("const P: &str = \"", "/", "Users", "/alice/bin\";\n");
    let linux_leak = concat!("const P: &str = \"", "/", "home", "/bob/bin\";\n");

    for (rel, payload) in [
        ("crates/demo/src/lib.rs", mac_leak),
        ("apps/cli/src/main.rs", linux_leak),
        ("spec/features/demo.feature", mac_leak),
        ("xtask/src/main.rs", linux_leak),
    ] {
        let clean = TempDir::new("personal-path-case")?;
        clean.write(rel, payload)?;
        assert!(
            check_no_personal_paths(&clean.path).is_err(),
            "expected personal-path error for `{rel}`"
        );
    }

    Ok(())
}

#[test]
fn load_snapshot_default_detector_catches_single_and_multiline_calls() {
    assert_eq!(
        find_load_snapshot_unwrap_or_default("let s = store.load_snapshot().unwrap_or_default();"),
        Some(1)
    );
    let multiline =
        "let s = coord\n    .store()\n    .load_snapshot()\n    .unwrap_or_default();\n";
    assert_eq!(find_load_snapshot_unwrap_or_default(multiline), Some(3));

    let safe = concat!(
        "// coord.store().load_snapshot().unwrap_or_default();\n",
        "let note = \".load_snapshot().unwrap_or_default()\";\n",
        "let snap = coord.store().load_snapshot()?;\n",
    );
    assert_eq!(find_load_snapshot_unwrap_or_default(safe), None);
}

#[test]
fn load_snapshot_default_check_scans_crates_and_apps() -> Result<(), String> {
    let dir = TempDir::new("load-snapshot")?;
    dir.write("crates/demo/src/lib.rs", "fn ok(s: &S) -> Result<T, E> { s.load_snapshot() }\n")?;
    dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
    assert_eq!(check_no_load_snapshot_unwrap_or_default(&dir.path), Ok(()));

    dir.write(
        "apps/cli/src/main.rs",
        "fn bad(s: &S) { let _ = s.load_snapshot().unwrap_or_default(); }\n",
    )?;
    assert!(check_no_load_snapshot_unwrap_or_default(&dir.path).is_err());
    Ok(())
}

#[test]
fn oracle_fingerprint_sort_check_rejects_sort_inside_from_view_only() -> Result<(), String> {
    let clean = "\
impl StateFingerprint {
    pub fn from_view(view: &ExecutionView<'_>) -> Self {
        // Never call items.sort() or items.sort_unstable() here.
        let _ = \"items.sort()\";
        Self { items: view.items() }
    }
    pub fn helper(mut xs: Vec<u32>) -> Vec<u32> {
        xs.sort();
        xs
    }
}
";
    assert_eq!(check_no_oracle_fingerprint_sort_in_source(clean), Ok(()));

    for bad_call in [
        "xs.sort();",
        "xs.sort_unstable();",
        "xs.sort_by(|a, b| a.cmp(b));",
        "xs.sort_unstable_by_key(|x| *x);",
    ] {
        let bad = format!(
            "impl StateFingerprint {{\n    pub fn from_view() -> Self {{\n        {bad_call}\n        Self\n    }}\n}}\n"
        );
        assert!(
            check_no_oracle_fingerprint_sort_in_source(&bad).is_err(),
            "expected failure for `{bad_call}`"
        );
    }

    assert!(check_no_oracle_fingerprint_sort_in_source("struct Other;").is_err());

    let dir = TempDir::new("oracle-sort")?;
    dir.write("crates/symbiote-sim/src/oracle.rs", clean)?;
    assert_eq!(check_no_oracle_fingerprint_sort(&dir.path), Ok(()));

    dir.write(
        "crates/symbiote-sim/src/oracle.rs",
        "impl StateFingerprint { pub fn from_view() { xs.sort_unstable(); } }\n",
    )?;
    assert!(check_no_oracle_fingerprint_sort(&dir.path).is_err());
    Ok(())
}
