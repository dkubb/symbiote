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
fn load_snapshot_default_detector_catches_single_and_multiline_calls() -> Result<(), String> {
    assert_eq!(
        find_load_snapshot_unwrap_or_default(
            "fn f() { let s = store.load_snapshot().unwrap_or_default(); }"
        )?,
        Some(1)
    );
    let multiline = "fn f() {\n    let s = coord\n        .store()\n        .load_snapshot()\n        .unwrap_or_default();\n}\n";
    assert_eq!(find_load_snapshot_unwrap_or_default(multiline)?, Some(4));

    let via_ok = "fn f() {\n    let s = store.load_snapshot().ok().unwrap_or_default();\n}\n";
    assert_eq!(find_load_snapshot_unwrap_or_default(via_ok)?, Some(2));

    let via_unwrap_or =
        "fn f() {\n    let s = (store.load_snapshot()).ok().unwrap_or_else(Default::default);\n}\n";
    assert_eq!(find_load_snapshot_unwrap_or_default(via_unwrap_or)?, Some(2));

    let safe = concat!(
        "fn f() -> Result<(), ()> {\n",
        "    // coord.store().load_snapshot().unwrap_or_default();\n",
        "    let note = \".load_snapshot().unwrap_or_default()\";\n",
        "    let snap = coord.store().load_snapshot()?;\n",
        "    let _ = (note, snap);\n",
        "    Ok(())\n",
        "}\n",
    );
    assert_eq!(find_load_snapshot_unwrap_or_default(safe)?, None);
    assert!(find_load_snapshot_unwrap_or_default("fn broken(").is_err());
    Ok(())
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

    let generic_impl_bad =
        "impl<T> StateFingerprint<T> {\n    pub fn from_view() {\n        xs.sort();\n    }\n}\n";
    assert!(
        check_no_oracle_fingerprint_sort_in_source(generic_impl_bad).is_err(),
        "expected generic impl StateFingerprint<T> sort to fail"
    );

    assert!(check_no_oracle_fingerprint_sort_in_source("struct Other;").is_err());
    assert!(check_no_oracle_fingerprint_sort_in_source("impl StateFingerprint {").is_err());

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

#[test]
fn unbounded_process_helper_detector_catches_direct_kill_ps_and_blocking_calls()
-> Result<(), String> {
    assert!(
        find_unbounded_process_helper(
            "fn f() { let _ = std::process::Command::new(\"/bin/kill\").spawn(); other(); x.y(); }"
        )?
        .is_some()
    );
    assert!(
        find_unbounded_process_helper("fn f() { let _ = Command::new(\"/bin/ps\").spawn(); }")?
            .is_some()
    );
    assert!(
        find_unbounded_process_helper(
            "fn f(cmd: &mut Command) { let _ = cmd.output(); other(); x.y(); }"
        )?
        .is_some()
    );
    assert!(
        find_unbounded_process_helper("fn f(child: Child) { let _ = child.wait_with_output(); }")?
            .is_some()
    );
    assert!(
        find_unbounded_process_helper(
            "fn f() { let _ = Command::new(\"/bin/sh\").arg(\"-c\").status(); }"
        )?
        .is_some()
    );

    let safe = "\
fn f(program: &str, task: &Task, cb: fn(), fns: &[fn()]) {
    cb();
    (cb)();
    fns[0]();
    let _ = single_call();
    let _ = Other::new(\"/bin/kill\");
    let _ = Command::other(\"/bin/kill\");
    let _ = Command::new();
    let _ = Command::new(123);
    let _ = task.status();
    let _ = task.status(1);
    let _ = task.output(1);
    let _ = task.wait_with_output(1);
    let _ = Command::new(\"/bin/echo\").spawn();
    let _ = Command::new(program).env_clear().spawn();
}
";
    assert_eq!(find_unbounded_process_helper(safe)?, None);
    assert!(find_unbounded_process_helper("fn broken(").is_err());
    Ok(())
}

#[test]
fn unbounded_process_helper_check_scans_prod_src_and_ignores_tests() -> Result<(), String> {
    let dir = TempDir::new("unbounded-helpers")?;
    dir.write(
        "crates/demo/src/lib.rs",
        "fn ok(program: &str) { let _ = Command::new(program).spawn(); }\n",
    )?;
    dir.write("crates/demo/src/README.md", "Command::new(\"/bin/kill\").output()\n")?;
    dir.write(
        "crates/demo/tests/unit/demo.rs",
        "fn t() { let _ = Command::new(\"/bin/sh\").output(); }\n",
    )?;
    dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
    assert_eq!(check_no_unbounded_process_helpers(&dir.path), Ok(()));

    dir.write("apps/cli/src/main.rs", "fn bad() { let _ = Command::new(\"/bin/ps\").spawn(); }\n")?;
    assert!(check_no_unbounded_process_helpers(&dir.path).is_err());

    let broken = TempDir::new("unbounded-helpers-broken")?;
    broken.write("crates/demo/src/lib.rs", "fn broken(\n")?;
    assert!(check_no_unbounded_process_helpers(&broken.path).is_err());

    let non_utf8 = TempDir::new("unbounded-helpers-non-utf8")?;
    std::fs::create_dir_all(non_utf8.path.join("crates/demo/src"))
        .map_err(|err| format!("mkdir failed: {err}"))?;
    std::fs::write(non_utf8.path.join("crates/demo/src/bad.rs"), [0xff, 0xfe])
        .map_err(|err| format!("write failed: {err}"))?;
    assert!(check_no_unbounded_process_helpers(&non_utf8.path).is_err());
    assert!(check_no_load_snapshot_unwrap_or_default(&non_utf8.path).is_err());
    assert!(check_no_personal_paths(&non_utf8.path).is_err());
    assert!(check_no_oracle_fingerprint_sort(&non_utf8.path).is_err());

    let broken_snap = TempDir::new("load-snapshot-broken")?;
    broken_snap.write("crates/demo/src/README.md", "ignore\n")?;
    broken_snap.write("crates/demo/src/lib.rs", "fn broken(\n")?;
    assert!(check_no_load_snapshot_unwrap_or_default(&broken_snap.path).is_err());
    Ok(())
}

#[test]
fn source_hygiene_covers_ast_edge_cases_and_io_errors() -> Result<(), String> {
    // Personal path: collect_files error and invalid UTF-8 read error.
    let file_crates = TempDir::new("hygiene-file-crates")?;
    file_crates.write("crates", "not a dir")?;
    assert!(check_no_personal_paths(&file_crates.path).is_err());
    assert!(check_no_load_snapshot_unwrap_or_default(&file_crates.path).is_err());
    assert!(check_no_unbounded_process_helpers(&file_crates.path).is_err());

    let bad_utf8 = TempDir::new("hygiene-utf8")?;
    bad_utf8.write_bytes("crates/demo/src/bad.rs", &[0xff])?;
    assert!(check_no_personal_paths(&bad_utf8.path).is_err());
    assert!(check_no_load_snapshot_unwrap_or_default(&bad_utf8.path).is_err());

    // load_snapshot: non-.rs file skipped, syntax error fails closed, AST edge variants.
    let load_dir = TempDir::new("hygiene-load-edges")?;
    load_dir.write("crates/demo/README.md", "s.load_snapshot().unwrap_or_default()\n")?;
    load_dir.write("crates/demo/src/ok.rs", "pub fn ok() {}\n")?;
    assert_eq!(check_no_load_snapshot_unwrap_or_default(&load_dir.path), Ok(()));

    load_dir.write("crates/demo/src/bad.rs", "fn broken(\n")?;
    assert!(check_no_load_snapshot_unwrap_or_default(&load_dir.path).is_err());

    assert_eq!(
        find_load_snapshot_unwrap_or_default(concat!(
            "fn ok(x: Option<u8>, s: &S) {\n",
            "    let _ = x.unwrap_or_default();\n",
            "    let _ = s.other().unwrap_or_default();\n",
            "    let _ = s.ok(1).unwrap_or_default();\n",
            "    let _ = s.load_snapshot(1).unwrap_or_default();\n",
            "}\n",
        ))?,
        None
    );
    assert_eq!(
        find_load_snapshot_unwrap_or_default(
            "fn dup(s: &S) { let _ = (s.load_snapshot().unwrap_or_default(), s.load_snapshot().unwrap_or_default()); }\n"
        )?,
        Some(1)
    );

    // oracle fingerprint sort: missing file, Paren/non-path self_ty, trait impl, const item,
    // and short-circuiting on multiple sorts / multiple impls.
    let missing_oracle = TempDir::new("hygiene-missing-oracle")?;
    assert!(check_no_oracle_fingerprint_sort(&missing_oracle.path).is_err());

    let clean_oracle = concat!(
        "trait Marker {}\n",
        "impl Marker for StateFingerprint {}\n",
        "impl &StateFingerprint {}\n",
        "impl OtherType { fn from_view() { xs.sort(); } }\n",
        "impl (StateFingerprint) {\n",
        "    const X: u8 = 1;\n",
        "    pub fn from_view() {}\n",
        "}\n",
    );
    assert_eq!(check_no_oracle_fingerprint_sort_in_source(clean_oracle), Ok(()));

    let multi_sort = concat!(
        "impl StateFingerprint {\n",
        "    pub fn from_view() { xs.sort(); ys.sort(); }\n",
        "}\n",
        "impl StateFingerprint {\n",
        "    pub fn other() {}\n",
        "}\n",
    );
    assert!(check_no_oracle_fingerprint_sort_in_source(multi_sort).is_err());

    Ok(())
}
