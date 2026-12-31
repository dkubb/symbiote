use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    VERUS_OBLIGATION_FLOORS, VerusPackage, check_verus_obligation_floor,
    clean_verus_partial_package, clean_verus_partial_package_with, discover_verus_packages,
    discover_xtask_verus_enabled, extract_ci_verus_pin, extract_exported_helper_ensures,
    find_verus_dir_with, parse_verus_bin_dir_override, parse_verus_cli_version,
    parse_verus_verified_count, plan_verus_feature_sets, read_local_verus_version,
    required_verus_obligation_floor, run_verus, run_verus_with, validate_verus_dir_version,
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
                "    pub struct NotAFn;\n",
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
        prop_assert_eq!(
            extract_exported_helper_ensures(&src),
            Ok(BTreeMap::from([
                (fn_a, concat!(
                    "ensures if x > 0 { out == x } else { out == 0 } , ",
                    "match x { 0 => out == 0 , _ => out >= 1 } , arr [0] == 1",
                ).into()),
                (fn_b, "ensures out == y".into()),
            ])),
        );

        let broken = "fn broken( {";
        prop_assert!(extract_exported_helper_ensures(broken).is_err());
    }

    #[test]
    fn methods_are_listed_under_the_name_of_their_type(
        ty in "[A-Z][a-z]{2,6}Type",
        method in "size_[a-z]{2,6}",
        limit in 1_u32..5000,
    ) {
        let clause = format!("ensures out <= {limit}");
        let inherent = format!(
            "impl<R> paths::{ty}<R, {{ {limit} }}> {{
                pub fn {method}() {clause} {{}}
                fn private() ensures false {{}}
            }}"
        );
        let free = format!("pub fn {method}() ensures out == 0 {{}}");
        let other_impls = format!(
            "impl<R> Display for {ty}<R> {{
                type Output = R;
                fn {method}() {clause} {{}}
            }}
            impl [u8] {{ pub fn {method}() {clause} {{}} }}"
        );
        let source = format!("verus! {{ {other_impls} {inherent} {free} }}");
        let expected = BTreeMap::from([
            (format!("{ty}::{method}"), clause.clone()),
            (format!("<{ty}:Display>::{method}"), clause.clone()),
            (format!("[u8]::{method}"), clause),
            (method.clone(), "ensures out == 0".to_owned()),
        ]);
        prop_assert_eq!(extract_exported_helper_ensures(&source), Ok(expected));

        let twice = format!("verus! {{ {inherent}\n{inherent} }}");
        prop_assert_eq!(
            extract_exported_helper_ensures(&twice),
            Err(format!(
                "duplicate postconditions for `{ty}::{method}` at line 6: the snapshot needs one entry per name"
            )),
        );
    }

    #[test]
    fn returns_clauses_in_nested_verus_macros(
        module in "module_[a-z]{2,6}",
        limit in 1u8..100,
    ) {
        let source = format!(
            "mod external;
            mod {module} {{
                verin::verus_! {{
                    mod inner {{
                        pub proof fn lemma() ensures #![auto] true {{}}
                        pub open spec fn count() -> int ensures true {{ {limit} }}
                        pub fn declared() -> u8 returns {limit};
                        pub(crate) async fn complete() -> Foo<{{ N }}>
                            requires {{ N > 0 }},
                            ensures {{ N > 0 }},
                                forall|size: int| size > 0 ==> {{
                                    let bytes = size;
                                    match bytes {{ 0 => false, _ => bytes > 0 }}
                                }},
                                f.ensures({limit}),
                            returns another(),
                        {{}}
                    }}
                    pub trait Contract {{
                        type Output;
                        fn count() -> u8 returns {limit};
                    }}
                }}
            }}"
        );

        prop_assert_eq!(
            extract_exported_helper_ensures(&source),
            Ok(BTreeMap::from([
                (format!("{module}::inner::lemma"), "ensures # ! [auto] true".into()),
                (format!("{module}::inner::count"), "ensures true".into()),
                (format!("{module}::inner::declared"), format!("returns {limit}")),
                (format!("{module}::inner::complete"), format!(
                    "ensures {{ N > 0 }} , forall | size : int | size > 0 ==> \
                     {{ let bytes = size ; match bytes {{ 0 => false , _ => bytes > 0 }} }} , \
                     f . ensures ({limit}) returns another ()",
                )),
                (format!("{module}::Contract::count"), format!("returns {limit}")),
            ])),
        );

        let without_clause = format!(
            "{source}\nverus! {{ mod {module} {{ mod inner {{ pub proof fn lemma() {{}} }} }} }}"
        );
        prop_assert_eq!(
            extract_exported_helper_ensures(&without_clause),
            extract_exported_helper_ensures(&source),
        );
        let twice = format!(
            "{source}\nverus! {{ mod {module} {{ mod inner {{ pub proof fn lemma() ensures true {{}} }} }} }}"
        );
        let line = source.lines().count() + 1;
        prop_assert_eq!(
            extract_exported_helper_ensures(&twice),
            Err(format!(
                "duplicate postconditions for `{module}::inner::lemma` at line {line}: the snapshot needs one entry per name"
            )),
        );
        let repeated_trait_method = format!(
            "verus! {{ pub trait Contract {{ fn {module}() ensures true;\nfn {module}() default_ensures true; }} }}"
        );
        prop_assert_eq!(
            extract_exported_helper_ensures(&repeated_trait_method),
            Err(format!(
                "duplicate postconditions for `Contract::{module}` at line 2: the snapshot needs one entry per name"
            )),
        );

        for invalid in ["pub {}", "pub fn () {}", "impl Missing;", "impl MissingAtEnd"] {
            let source = format!("verus! {{ pub fn {module}() {{}} {invalid} }}");
            let error = extract_exported_helper_ensures(&source).unwrap_err();
            prop_assert!(error.starts_with("failed to parse `verus!` at line 1:"), "{}", error);
            prop_assert!(error.contains("expected"), "{}", error);
        }

        let prelude = format!("#!/usr/bin/env rust-script\nmod {module};\n{}", "\n".repeat(usize::from(limit)));
        let macro_line = prelude.lines().count() + 1;
        let source = format!("{prelude}verin::verus_! {{\n    impl MissingAtEnd\n}}");
        let error = extract_exported_helper_ensures(&source).unwrap_err();
        prop_assert!(error.starts_with(&format!("failed to parse `verus_!` at line {macro_line}:")), "{}", error);
        prop_assert!(error.contains("unexpected end of input"), "{}", error);

        let source = format!("{prelude}verus! {{\n    pub fn ();\n}}");
        let error = extract_exported_helper_ensures(&source).unwrap_err();
        let error_line = macro_line + 1;
        prop_assert!(error.starts_with(&format!("failed to parse `verus!` at line {error_line}:")), "{}", error);
        prop_assert!(error.contains("expected identifier"), "{}", error);
    }

    #[test]
    fn retains_each_kind_of_postcondition(
        method in "read_[a-z]{2,6}",
        limit in 1u8..100,
    ) {
        let source = format!(
            "#[cfg(unix)]
            pub fn {method}() {{}}
            #[cfg(not(unix))]
            pub fn {method}() {{}}
            impl Clone for P<A> {{ fn clone(&self) -> Self {{ todo!() }} }}
            impl Clone for P<B> {{ fn clone(&self) -> Self {{ todo!() }} }}
            verus! {{
                pub fn atomic_without_ensures() atomically (update) {{ requires true, }} {{}}
                pub trait T {{
                    fn defaulted() -> (out: u8) default_ensures out <= {limit};
                    fn atomic() -> (out: u8) atomically (update) {{ ensures out <= {limit}, }};
                    fn {method}() -> (out: u8)
                        atomically (update) {{ requires true, ensures #![auto] out <= {limit}, }},
                        ensures out <= {limit},
                        default_ensures out <= {limit},
                        returns {limit};
                }}
            }}"
        );
        prop_assert_eq!(
            extract_exported_helper_ensures(&source),
            Ok(BTreeMap::from([
                ("T::defaulted".into(), format!("default_ensures out <= {limit}")),
                ("T::atomic".into(), format!("atomically {{ ensures out <= {limit} }}")),
                (format!("T::{method}"), format!(
                    "atomically {{ ensures # ! [auto] out <= {limit} }} ensures out <= {limit} \
                     default_ensures out <= {limit} returns {limit}"
                )),
            ])),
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
    fn ensures_snapshot_round_trips_and_reports_exported_clause_changes(
        symbol in "[a-z]{2,8}",
        limit in 1u8..100,
    ) {
        use crate::verify_checks::{check_ensures_clauses, write_ensures_snapshot};

        let dir = PropTempDir::new("check_ensures_clauses").map_err(TestCaseError::fail)?;
        let root = &dir.path;
        let snapshot = "xtask/ensures-snapshot.txt";
        let path = "crates/symbiote-event-log/src/proofs.rs";
        let nested = "crates/symbiote-scheduler/src/nested/proofs.rs";
        let write = ["--write-ensures".to_owned()];
        let check = ["--check=check_ensures_clauses".to_owned()];
        let snapshot_file = root.join(snapshot);
        let symbol = format!("helper_{symbol}");

        let missing = crate::run_verify(root, &check).unwrap_err();
        prop_assert!(missing.contains(snapshot) && missing.contains("--write-ensures"), "{}", missing);
        let bad_write = write_ensures_snapshot(root).unwrap_err();
        prop_assert!(bad_write.contains("failed to write"), "{}", bad_write);
        dir.write("xtask/Cargo.toml", b"untouched").map_err(TestCaseError::fail)?;
        dir.write("crates/symbiote-event-log/src/nested/ignored.md", b"not Rust")
            .map_err(TestCaseError::fail)?;

        let original = format!(
            "verus! {{
                pub fn {symbol}() ensures out == {limit}, out > 0 {{}}
                pub fn deleted() ensures true {{}}
                pub fn hidden() ensures true {{}}
                pub fn no_clause() ensures true {{}}
                pub fn returning() -> u8 returns {limit} {{}}
                pub fn ignored() {{}}
            }}"
        );
        dir.write(path, original.as_bytes()).map_err(TestCaseError::fail)?;
        crate::run_verify(root, &write).map_err(TestCaseError::fail)?;
        let baseline = fs::read_to_string(&snapshot_file).map_err(|err| TestCaseError::fail(err.to_string()))?;
        let mut entries = [
            format!("{path} {symbol}\n  ensures out == {limit} , out > 0\n"),
            format!("{path} deleted\n  ensures true\n"),
            format!("{path} hidden\n  ensures true\n"),
            format!("{path} no_clause\n  ensures true\n"),
            format!("{path} returning\n  returns {limit}\n"),
        ];
        entries.sort();
        prop_assert_eq!(&baseline, &entries.concat());
        prop_assert_eq!(crate::run_verify(root, &check), Ok(()));

        let changed_source = format!(
            "verus! {{
                pub fn {symbol}() ensures out > 0 {{}}
                fn hidden() ensures true {{}}
                pub fn no_clause() {{}}
                pub fn returning() -> u8 ensures {limit} {{}}
                pub fn introduced() ensures true {{}}
            }}"
        );
        dir.write(path, changed_source.as_bytes()).map_err(TestCaseError::fail)?;
        dir.write(nested, b"verus! { impl Holder { pub fn size(&self) ensures r\"a\nb\" == r\"a\nb\" {} } }")
            .map_err(TestCaseError::fail)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(".", root.join("crates/symbiote-scheduler/src/cycle"))
            .map_err(|err| TestCaseError::fail(err.to_string()))?;
        let error = check_ensures_clauses(root).unwrap_err();
        for diagnostic in [
            format!("changed postconditions for `{symbol}` in `{path}`:\n  expected: ensures out == {limit} , out > 0\n  actual:   ensures out > 0"),
            format!("removed postconditions for `deleted` in `{path}`"),
            format!("removed postconditions for `hidden` in `{path}`"),
            format!("removed postconditions for `no_clause` in `{path}`"),
            format!("changed postconditions for `returning` in `{path}`:\n  expected: returns {limit}\n  actual:   ensures {limit}"),
            format!("new postconditions for `introduced` in `{path}`"),
            format!("new postconditions for `Holder::size` in `{nested}`"),
        ] {
            prop_assert!(error.contains(&diagnostic), "expected {}, got {}", diagnostic, error);
        }
        prop_assert!(error.contains("review the diff") && error.contains("removes a guarantee"));
        prop_assert_eq!(run_verus(root), Err(error));

        crate::run_verify(root, &write).map_err(TestCaseError::fail)?;
        let generated = fs::read_to_string(&snapshot_file).map_err(|err| TestCaseError::fail(err.to_string()))?;
        prop_assert_eq!(check_ensures_clauses(root), Ok(()));
        crate::run_verify(root, &write).map_err(TestCaseError::fail)?;
        prop_assert_eq!(fs::read_to_string(&snapshot_file).ok(), Some(generated));
        prop_assert_eq!(fs::read_to_string(root.join("xtask/Cargo.toml")).ok(), Some("untouched".to_owned()));

        fs::remove_file(root.join(nested)).map_err(|err| TestCaseError::fail(err.to_string()))?;
        let removed = check_ensures_clauses(root).unwrap_err();
        prop_assert!(removed.contains("removed postconditions for `Holder::size`") && removed.contains(nested));
        dir.write(path, b"fn broken( {").map_err(TestCaseError::fail)?;
        prop_assert!(check_ensures_clauses(root).is_err_and(|err| err.contains("failed to parse Rust source")));
        dir.write(path, &[0xff]).map_err(TestCaseError::fail)?;
        prop_assert!(check_ensures_clauses(root).is_err_and(|err| err.contains("failed to read")));
        dir.write(path, original.as_bytes()).map_err(TestCaseError::fail)?;

        let first_name = entries[0].split_whitespace().nth(1).unwrap();
        let duplicate = format!("duplicate entry for `{first_name}` in `{path}` at line 11 of");
        for (text, want) in [
            (format!("{symbol}\n"), "invalid entry"),
            (format!("{symbol}\n  ensures true\n"), "invalid entry"),
            (format!("{symbol}.txt helper\n  ensures true\n"), "invalid entry"),
            (format!("{path} \n  ensures true\n"), "invalid entry"),
            (format!("{path} {symbol}\ntrue\n"), "invalid entry"),
            (format!("{path} {symbol}\n  \n"), "invalid entry"),
            (format!("{baseline}{symbol}\n"), "invalid entry at line 11 of"),
            (format!("{baseline}{}", entries[0]), duplicate.as_str()),
            (baseline.trim_end().to_owned(), "generated order or format"),
        ] {
            dir.write(snapshot, text.as_bytes()).map_err(TestCaseError::fail)?;
            let error = check_ensures_clauses(root).unwrap_err();
            prop_assert!(error.contains(want), "{}", error);
            prop_assert!(error.contains(snapshot) && error.contains("--write-ensures"), "{}", error);
        }
        dir.write(snapshot, baseline.as_bytes()).map_err(TestCaseError::fail)?;
        dir.write("crates/symbiote-context/src", b"not a directory").map_err(TestCaseError::fail)?;
        prop_assert!(check_ensures_clauses(root).is_err_and(|err| err.contains("failed to read directory")));
        prop_assert!(write_ensures_snapshot(root).is_err_and(|err| err.contains("failed to read directory")));
        prop_assert_eq!(fs::read_to_string(&snapshot_file).ok(), Some(baseline));
    }

    #[test]
    fn verify_ensures_discovery_version_validation_and_runner_work_end_to_end(
        ver in "0\\.2026\\.12\\.0[1-9]\\.abcdef0",
    ) {
        let real_repo = crate::resolve_repo_root().map_err(TestCaseError::fail)?;
        prop_assert!(crate::verify_checks::check_ensures_clauses(&real_repo).is_ok());

        let dir = PropTempDir::new("e2e").map_err(TestCaseError::fail)?;
        let repo = dir.path.join("repo");
        fs::create_dir_all(&repo).map_err(|e| TestCaseError::fail(e.to_string()))?;

        // Verus checks the snapshot before discovering packages.
        prop_assert!(run_verus(&repo).is_err());
        dir.write("repo/xtask/ensures-snapshot.txt", b"").map_err(TestCaseError::fail)?;

        // `discover_verus_packages` & `discover_xtask_verus_enabled`:
        // Empty repo -> empty packages, xtask disabled, `run_verus_with` returns Ok(()).
        prop_assert!(discover_verus_packages(&repo).map_err(TestCaseError::fail)?.is_empty());
        prop_assert!(!discover_xtask_verus_enabled(&repo).map_err(TestCaseError::fail)?);
        prop_assert!(
            run_verus_with(&repo, None, "cargo-verus", OsStr::new("cargo"), None).is_ok()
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
            run_verus_with(&repo, None, "cargo-verus", OsStr::new("cargo"), None).is_err()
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
            run_verus_with(&repo, None, "cargo-verus", OsStr::new("cargo"), None).is_err()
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
            run_verus_with(&repo, None, "cargo-verus", OsStr::new("cargo"), None).is_err()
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
