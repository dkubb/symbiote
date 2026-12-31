use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    ExportedHelperEnsures, VERUS_OBLIGATION_FLOORS, VerusPackage, check_verus_obligation_floor,
    clean_verus_partial_package, clean_verus_partial_package_with, discover_verus_packages,
    discover_xtask_verus_enabled, extract_ci_verus_pin, extract_exported_helper_ensures,
    find_verus_dir_with, parse_verus_bin_dir_override, parse_verus_cli_version,
    parse_verus_verified_count, plan_verus_feature_sets, read_local_verus_version,
    required_verus_obligation_floor, run_verus, run_verus_with, validate_verus_dir_version,
    verify_core_helper_ensures_manifest, verify_exported_helper_ensures,
    verus_partial_target_dir_with,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-verus-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("create_dir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("create_dir_all failed: {err}"))?;
        }
        fs::write(&target, bytes).map_err(|err| format!("write failed: {err}"))?;
        Ok(target)
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn ci_yml_with_pin(ver: &str) -> String {
    format!(
        "https://github.com/verus-lang/verus/releases/download/release/{ver}/verus-{ver}-x86-linux.zip\n"
    )
}

proptest! {
    #[test]
    fn obligation_floors_and_verified_count_parser_enforce_monotone_bounds(
        floor_idx in 0usize..VERUS_OBLIGATION_FLOORS.len(),
        extra in 0usize..50,
        has_routing in any::<bool>(),
    ) {
        let entry = VERUS_OBLIGATION_FLOORS[floor_idx];
        let features = if has_routing { "verus,routing" } else { "verus" };
        let expected_floor = if has_routing {
            entry.routing_min_verified.unwrap_or(entry.min_verified)
        } else {
            entry.min_verified
        };
        prop_assert_eq!(required_verus_obligation_floor(entry.package, features), Ok(expected_floor));
        prop_assert!(required_verus_obligation_floor("nonexistent-crate", "verus").is_err());

        // Summed multi-line output >= floor succeeds.
        let part_a = expected_floor / 2;
        let part_b = expected_floor - part_a + extra;
        let ok_stdout = format!(
            "verification results:: {part_a} verified, 0 errors\n\
             verification results:: {part_b} verified, 0 errors\n"
        );
        prop_assert_eq!(
            parse_verus_verified_count(&ok_stdout, entry.package, features),
            Ok(expected_floor + extra)
        );
        prop_assert_eq!(
            check_verus_obligation_floor(entry.package, features, &ok_stdout),
            Ok((expected_floor + extra, expected_floor))
        );

        // Below-floor fails closed.
        let low = expected_floor.saturating_sub(1);
        let low_stdout = format!("verification results:: {low} verified, 0 errors\n");
        prop_assert!(check_verus_obligation_floor(entry.package, features, &low_stdout).is_err());

        // Non-zero errors and missing summary fail closed.
        let err_stdout = format!("verification results:: {expected_floor} verified, 1 errors\n");
        prop_assert!(parse_verus_verified_count(&err_stdout, entry.package, features).is_err());
        prop_assert!(parse_verus_verified_count("no results", entry.package, features).is_err());
        prop_assert!(check_verus_obligation_floor("unknown", features, &ok_stdout).is_err());
        prop_assert!(check_verus_obligation_floor(entry.package, features, "no results").is_err());
    }

    #[test]
    fn plan_verus_feature_sets_covers_all_eight_boolean_combinations(
        has_serde in any::<bool>(),
        has_schemars in any::<bool>(),
        has_routing in any::<bool>(),
    ) {
        let pkg = VerusPackage {
            name: "demo".to_owned(),
            has_serde,
            has_schemars,
            has_routing,
        };
        let sets = plan_verus_feature_sets(&pkg);
        prop_assert_eq!(sets.len(), 1);
        let feats = sets[0];
        prop_assert!(feats.contains("verus"));
        prop_assert_eq!(feats.contains("serde"), has_serde);
        prop_assert_eq!(feats.contains("schemars"), has_schemars);
        prop_assert_eq!(feats.contains("routing"), has_routing);
    }

    #[test]
    fn ci_pin_cli_version_override_and_target_dir_parsers_behave_deterministically(
        ver_a in "0\\.2026\\.[0-9]{2}\\.[0-9]{2}\\.[a-f0-9]{7}",
        ver_b in "0\\.2026\\.[0-9]{2}\\.[0-9]{2}\\.[a-f0-9]{7}",
    ) {
        prop_assume!(ver_a != ver_b);
        let single = ci_yml_with_pin(&ver_a);
        prop_assert_eq!(extract_ci_verus_pin(&single), Ok(ver_a.clone()));

        let dup_same = format!("{single}{single}");
        prop_assert_eq!(extract_ci_verus_pin(&dup_same), Ok(ver_a.clone()));

        let conflicting = format!("{single}{}", ci_yml_with_pin(&ver_b));
        prop_assert!(extract_ci_verus_pin(&conflicting).is_err());

        let mismatched = format!(
            "verus-lang/verus/releases/download/release/{ver_a}/verus-{ver_b}-x86-linux.zip"
        );
        prop_assert!(extract_ci_verus_pin(&mismatched).is_err());
        prop_assert!(extract_ci_verus_pin("no pin here").is_err());

        let cli_out = format!("Verus\n  Version: {ver_a}\n  Profile: release\n");
        prop_assert_eq!(parse_verus_cli_version(&cli_out), Some(ver_a));
        prop_assert_eq!(parse_verus_cli_version("no version"), None);

        prop_assert_eq!(parse_verus_bin_dir_override(None), None);
        prop_assert_eq!(parse_verus_bin_dir_override(Some("   ".to_owned())), None);
        prop_assert_eq!(
            parse_verus_bin_dir_override(Some("/opt/verus".to_owned())),
            Some(PathBuf::from("/opt/verus"))
        );

        let root = Path::new("/repo");
        prop_assert_eq!(
            verus_partial_target_dir_with(root, None, Some(OsStr::new("/custom"))),
            PathBuf::from("/custom/verus-partial")
        );
        prop_assert_eq!(
            verus_partial_target_dir_with(root, Some("xtask/Cargo.toml"), None),
            PathBuf::from("/repo/xtask/target/verus-partial")
        );
        prop_assert_eq!(
            verus_partial_target_dir_with(root, None, None),
            PathBuf::from("/repo/target/verus-partial")
        );
    }

    #[test]
    fn extract_exported_helper_ensures_canonicalizes_verus_clauses(
        fn_a in "helper_[a-z]{2,6}",
        fn_b in "const_[a-z]{2,6}",
    ) {
        let src = format!(
            concat!(
                "struct Plain;\n",
                "other_macro! {{ pub fn ignored() {{}} }}\n",
                "verus! {{\n",
                "    pub {{}}\n",
                "    pub struct NotAFn;\n",
                "    pub fn () {{}}\n",
                "    pub(crate) fn {fn_a}(x: u64) -> (out: u64)\n",
                "        ensures\n",
                "            if x > 0 {{ out == x }} else {{ out == 0 }},\n",
                "            match x {{ 0 => out == 0, _ => out >= 1 }},\n",
                "            arr[0] == 1,\n",
                "        decreases x,\n",
                "        opens_invariants none,\n",
                "    {{ x }}\n",
                "    pub const fn {fn_b}(y: u64) -> (out: u64)\n",
                "        ensures out == y,\n",
                "    {{ y }}\n",
                "    pub fn trailing_sig_no_body(z: u64);\n",
                "}}\n",
            ),
            fn_a = fn_a,
            fn_b = fn_b,
        );
        let extracted = extract_exported_helper_ensures(&src);
        prop_assert!(extracted.is_ok());
        if let Ok(map) = extracted {
            prop_assert!(map.contains_key(&fn_a));
            prop_assert_eq!(map.get(&fn_b).map(String::as_str), Some("out == y"));
        }

        let broken = "fn broken( {";
        prop_assert!(extract_exported_helper_ensures(broken).is_err());
    }

    #[test]
    fn methods_are_listed_under_the_name_of_their_type(
        ty in "[A-Z][a-z]{2,6}Type",
        method in "size_[a-z]{2,6}",
        limit in 1_u32..5000,
    ) {
        let clause = format!("out <= {limit}");
        let inherent = format!(
            "impl<R> paths::{ty}<R, {{ {limit} }}> {{ pub fn {method}() ensures {clause} {{}} }}"
        );
        let free = format!("pub fn {method}() ensures out == 0 {{}}");
        let skipped = format!(
            "impl<R> Display for {ty}<R> {{ pub fn {method}() {{}} }} impl [u8] {{}} impl Missing; "
        );
        let source = format!("verus! {{ {skipped} {inherent} {free} impl MissingAtEnd }}");
        let expected = BTreeMap::from([
            (format!("{ty}::{method}"), clause),
            (method.clone(), "out == 0".to_owned()),
        ]);
        prop_assert_eq!(extract_exported_helper_ensures(&source), Ok(expected));

        let twice = format!("verus! {{ {inherent} {inherent} }}");
        prop_assert_eq!(
            extract_exported_helper_ensures(&twice),
            Err(format!("two exported helpers have the name `{ty}::{method}`"))
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2))]

    #[test]
    fn linked_worktrees_use_the_verus_of_the_main_checkout(
        ver in "0\\.2026\\.12\\.0[1-9]\\.abcdef0",
    ) {
        super::tests::check_linked_worktree(&ver).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn verify_ensures_discovery_version_validation_and_runner_work_end_to_end(
        ver in "0\\.2026\\.12\\.0[1-9]\\.abcdef0",
    ) {
        let real_repo = crate::resolve_repo_root().map_err(TestCaseError::fail)?;
        prop_assert!(verify_core_helper_ensures_manifest(&real_repo).is_ok());

        let dir = PropTempDir::new("e2e").map_err(TestCaseError::fail)?;
        let repo = dir.path.join("repo");
        fs::create_dir_all(&repo).map_err(|e| TestCaseError::fail(e.to_string()))?;

        // Public `run_verus` fails closed immediately on empty repo (missing helper files).
        prop_assert!(run_verus(&repo).is_err());

        // `verify_exported_helper_ensures`: missing file, unparseable file, missing fn, mismatched ensures,
        // and repeated lookup in same file (hitting cache).
        let expected_pair = [
            ExportedHelperEnsures { rel_path: "src/h.rs", fn_name: "f1", ensures: "out == 1" },
            ExportedHelperEnsures { rel_path: "src/h.rs", fn_name: "f2", ensures: "out == 2" },
        ];
        prop_assert!(verify_exported_helper_ensures(&repo, &expected_pair).is_err());
        dir.write("repo/src/h.rs", b"fn broken( {").map_err(TestCaseError::fail)?;
        prop_assert!(verify_exported_helper_ensures(&repo, &expected_pair).is_err());
        dir.write("repo/src/h.rs", b"verus! { pub fn f1() ensures out == 1 {} }")
            .map_err(TestCaseError::fail)?;
        prop_assert!(verify_exported_helper_ensures(&repo, &expected_pair).is_err());
        dir.write(
            "repo/src/h.rs",
            b"verus! { pub fn f1() ensures out == 1 {} pub fn f2() ensures out == 999 {} }",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(verify_exported_helper_ensures(&repo, &expected_pair).is_err());
        dir.write(
            "repo/src/h.rs",
            b"verus! { pub fn f1() ensures out == 1 {} pub fn f2() ensures out == 2 {} }",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(verify_exported_helper_ensures(&repo, &expected_pair).is_ok());

        // `discover_verus_packages` & `discover_xtask_verus_enabled`:
        // Empty repo -> empty packages, xtask disabled, `run_verus_with` returns Ok(()).
        prop_assert!(discover_verus_packages(&repo).map_err(TestCaseError::fail)?.is_empty());
        prop_assert!(!discover_xtask_verus_enabled(&repo).map_err(TestCaseError::fail)?);
        prop_assert!(
            run_verus_with(&repo, &[], None, "cargo-verus", OsStr::new("cargo"), None).is_ok()
        );

        // Package discovery error & skip paths.
        dir.write("repo/crates/nocargo/readme.md", b"x").map_err(TestCaseError::fail)?;
        dir.write("repo/crates/noverus/Cargo.toml", b"[package]\nname = \"nv\"\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(discover_verus_packages(&repo).map_err(TestCaseError::fail)?.is_empty());

        dir.write(
            "repo/crates/noname/Cargo.toml",
            b"[package.metadata.verus]\nverify = true\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(discover_verus_packages(&repo).is_err());
        dir.write("repo/crates/noname/Cargo.toml", b"bad = [toml\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(discover_verus_packages(&repo).is_err());
        dir.write("repo/crates/noname/Cargo.toml", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(discover_verus_packages(&repo).is_err());
        prop_assert!(
            run_verus_with(&repo, &[], None, "cargo-verus", OsStr::new("cargo"), None).is_err()
        );
        drop(fs::remove_dir_all(repo.join("crates/noname")));

        // Error propagation from `discover_package_dirs` when `crates` is unreadable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked_crates = dir.path.join("locked_repo");
            fs::create_dir_all(locked_crates.join("crates"))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let orig = fs::metadata(locked_crates.join("crates"))
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(locked_crates.join("crates"), fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let disc_err = discover_verus_packages(&locked_crates);
            fs::set_permissions(locked_crates.join("crates"), orig)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(disc_err.is_err());
        }

        // xtask manifest errors & valid enabled/disabled states.
        dir.write("repo/xtask/Cargo.toml", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(discover_xtask_verus_enabled(&repo).is_err());
        prop_assert!(
            run_verus_with(&repo, &[], None, "cargo-verus", OsStr::new("cargo"), None).is_err()
        );
        dir.write("repo/xtask/Cargo.toml", b"bad = [toml\n").map_err(TestCaseError::fail)?;
        prop_assert!(discover_xtask_verus_enabled(&repo).is_err());
        dir.write(
            "repo/xtask/Cargo.toml",
            b"[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(discover_xtask_verus_enabled(&repo).map_err(TestCaseError::fail)?);

        // `find_verus_dir_with`, `read_local_verus_version`, `validate_verus_dir_version`:
        prop_assert!(find_verus_dir_with(&repo, None).is_err());
        // `run_verus_with` propagates `find_verus_dir_with` error when `ci.yml` is absent.
        prop_assert!(
            run_verus_with(&repo, &[], None, "cargo-verus", OsStr::new("cargo"), None).is_err()
        );
        dir.write("repo/.github/workflows/ci.yml", ci_yml_with_pin(&ver).as_bytes())
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(find_verus_dir_with(&repo, None), Ok(None));

        let custom_dir = dir.path.join("custom_verus");
        fs::create_dir_all(&custom_dir).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(find_verus_dir_with(&repo, Some(&custom_dir)).is_err());
        prop_assert!(read_local_verus_version(&custom_dir).is_err());
        prop_assert!(validate_verus_dir_version(&custom_dir, &ver).is_err());

        dir.write("custom_verus/cargo-verus", b"#!/bin/sh\n").map_err(TestCaseError::fail)?;
        dir.write("custom_verus/version.json", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(read_local_verus_version(&custom_dir).is_err());
        dir.write("custom_verus/version.json", b"bad: [yaml\n").map_err(TestCaseError::fail)?;
        prop_assert!(read_local_verus_version(&custom_dir).is_err());
        dir.write("custom_verus/version.json", b"{}\n").map_err(TestCaseError::fail)?;
        prop_assert!(read_local_verus_version(&custom_dir).is_err());
        dir.write(
            "custom_verus/version.json",
            b"{\"verus\":{\"version\":\"0.0.0.mismatch\"}}\n",
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(validate_verus_dir_version(&custom_dir, &ver).is_err());

        dir.write(
            "custom_verus/version.json",
            format!("{{\"verus\":{{\"version\":\"{ver}\"}}}}\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(find_verus_dir_with(&repo, Some(&custom_dir)).is_ok());

        // `clean_verus_partial_package`: absent dir returns Ok(()).
        prop_assert!(clean_verus_partial_package(&repo, None, "symbiote-sim").is_ok());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            // `read_local_verus_version` CLI fallback paths (no version.json).
            let cli_dir = dir.path.join("cli_verus");
            let verus_script = dir
                .write("cli_verus/verus", b"#!/bin/sh\nexit 0\n")
                .map_err(TestCaseError::fail)?;
            // Non-executable -> spawn error.
            fs::set_permissions(&verus_script, fs::Permissions::from_mode(0o644))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(read_local_verus_version(&cli_dir).is_err());
            fs::set_permissions(&verus_script, fs::Permissions::from_mode(0o755))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            // Missing Version line.
            prop_assert!(read_local_verus_version(&cli_dir).is_err());
            // Non-zero exit.
            dir.write("cli_verus/verus", b"#!/bin/sh\nexit 1\n").map_err(TestCaseError::fail)?;
            prop_assert!(read_local_verus_version(&cli_dir).is_err());
            // Valid Version line.
            dir.write(
                "cli_verus/verus",
                format!("#!/bin/sh\nprintf 'Verus\\n  Version: {ver}\\n'\n").as_bytes(),
            )
            .map_err(TestCaseError::fail)?;
            prop_assert_eq!(read_local_verus_version(&cli_dir), Ok(ver.clone()));

            // `clean_verus_partial_package_with` when target/verus-partial exists:
            let partial_dir = repo.join("target/verus-partial");
            fs::create_dir_all(&partial_dir).map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(
                clean_verus_partial_package_with(
                    &repo,
                    None,
                    "symbiote-sim",
                    OsStr::new("/nonexistent/cargo"),
                    None,
                )
                .is_err()
            );

            let fake_cargo = dir.path.join("fake-cargo");
            let write_exec = |p: &Path, body: &str| -> Result<(), String> {
                fs::write(p, body).map_err(|e| format!("write: {e}"))?;
                fs::set_permissions(p, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("chmod: {e}"))
            };
            write_exec(&fake_cargo, "#!/bin/sh\necho clean fail >&2\nexit 1\n")
                .map_err(TestCaseError::fail)?;
            prop_assert!(
                clean_verus_partial_package_with(
                    &repo,
                    Some("xtask/Cargo.toml"),
                    "xtask",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_err()
            );
            write_exec(&fake_cargo, "#!/bin/sh\nexit 0\n").map_err(TestCaseError::fail)?;
            prop_assert!(
                clean_verus_partial_package_with(
                    &repo,
                    Some("xtask/Cargo.toml"),
                    "xtask",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_ok()
            );

            // End-to-end `run_verus_with` with a workspace crate (`symbiote-sim`) and `xtask`.
            dir.write(
                "repo/crates/symbiote-sim/Cargo.toml",
                b"[package]\nname = \"symbiote-sim\"\n[package.metadata.verus]\nverify = true\n",
            )
            .map_err(TestCaseError::fail)?;

            // 1. Fallback program (no local .tools dir) that fails to spawn.
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "/nonexistent/cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_err()
            );

            // 2. Local `.tools/verus-arm64-macos/cargo-verus` auto-discovered.
            let tools_dir = repo.join(".tools/verus-arm64-macos");
            fs::create_dir_all(&tools_dir).map_err(|e| TestCaseError::fail(e.to_string()))?;
            dir.write(
                "repo/.tools/verus-arm64-macos/version.json",
                format!("{{\"verus\":{{\"version\":\"{ver}\"}}}}\n").as_bytes(),
            )
            .map_err(TestCaseError::fail)?;
            let fake_verus = tools_dir.join("cargo-verus");

            // Non-zero exit fails.
            write_exec(&fake_verus, "#!/bin/sh\nexit 1\n").map_err(TestCaseError::fail)?;
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_err()
            );

            // Auto-chosen trigger note in stdout or stderr fails.
            write_exec(
                &fake_verus,
                "#!/bin/sh\nprintf 'note: automatically chose triggers\\nverification results:: 999 verified, 0 errors\\n'\n",
            )
            .map_err(TestCaseError::fail)?;
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_err()
            );
            write_exec(
                &fake_verus,
                "#!/bin/sh\necho 'automatically chose triggers' >&2\nprintf 'verification results:: 999 verified, 0 errors\\n'\n",
            )
            .map_err(TestCaseError::fail)?;
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_err()
            );

            // Pin exact `xtask` floor witnesses (1029 rejects, 1030 accepts) independently
            // so lowering `xtask`'s floor fails this test immediately.
            prop_assert_eq!(
                check_verus_obligation_floor(
                    "xtask",
                    "verus",
                    "verification results:: 1030 verified, 0 errors\n",
                ),
                Ok((1030, 1030))
            );
            prop_assert!(
                check_verus_obligation_floor(
                    "xtask",
                    "verus",
                    "verification results:: 1029 verified, 0 errors\n",
                )
                .as_ref()
                .is_err_and(|m| m.contains("1029 < floor 1030"))
            );

            // Passing floor for `symbiote-sim` (>= 154) but failing floor for `xtask` (1029 < 1030)
            // covers `check_verus_obligation_floor` error inside `run_verus_command` AND
            // `run_verus_for_manifest` error propagation inside `run_verus_with`.
            write_exec(
                &fake_verus,
                "#!/bin/sh\nprintf 'verification results:: 1029 verified, 0 errors\\n'\n",
            )
            .map_err(TestCaseError::fail)?;
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .as_ref()
                .is_err_and(|m| m.contains("1029 < floor 1030"))
            );

            // Exact floor boundary for `xtask` (1030 >= 1030) and `symbiote-sim` (>= 154) succeeds.
            write_exec(
                &fake_verus,
                "#!/bin/sh\nprintf 'verification results:: 1030 verified, 0 errors\\n'\n",
            )
            .map_err(TestCaseError::fail)?;
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_ok()
            );

            // Also cover xtask-disabled branch when packages is non-empty, and xtask clean error.
            dir.write(
                "repo/xtask/Cargo.toml",
                b"[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = false\n",
            )
            .map_err(TestCaseError::fail)?;
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_ok()
            );

            // Cover clean_verus_partial failure propagation for both crate and xtask.
            write_exec(&fake_cargo, "#!/bin/sh\nexit 1\n").map_err(TestCaseError::fail)?;
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_err()
            );
            drop(fs::remove_dir_all(repo.join("crates/symbiote-sim")));
            dir.write(
                "repo/xtask/Cargo.toml",
                b"[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n",
            )
            .map_err(TestCaseError::fail)?;
            prop_assert!(
                run_verus_with(
                    &repo,
                    &[],
                    None,
                    "cargo-verus",
                    fake_cargo.as_os_str(),
                    Some(repo.join("target").as_os_str()),
                )
                .is_err()
            );
        }
    }
}
