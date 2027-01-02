//! Exercise both suites through the publishable gate with real Git diffs and
//! small, controlled llvm-cov and cargo-mutants reports.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::domain::GateKind;
use crate::gate::test_support::{COMPLETE, changes, output, read_log, repository};
use crate::gate::{Level, diff, execute, invoke, judge, parse};
use crate::tests::TestTempDir;

const INCOMPLETE: &str = r#"{"status":"incomplete","error":"watcher stopped"}"#;
const SOURCE: &str = "crates/a/src/lib.rs";
const OTHER_SOURCE: &str = "crates/b/src/lib.rs";
const TOOL: &str = "xtask/src/main.rs";

fn file(path: &str, covered: u64) -> Value {
    let axis = json!({"count":1, "covered":covered});
    json!({"filename":path,"summary":{
        "lines":axis, "regions":axis, "functions":axis, "branches":axis
    }})
}

fn report() -> String {
    json!({"data":[{"files":[file("other.rs",0),file(SOURCE,1),file(OTHER_SOURCE,1),file(TOOL,1)],"functions":[]}]})
        .to_string()
}

#[test]
fn skips_deleted_sources_and_rejects_invalid_coverage_inputs() -> Result<(), String> {
    check_coverage_inputs("sample")
}

pub(in crate::gate) fn check_coverage_inputs(name: &str) -> Result<(), String> {
    let dir = TestTempDir::new("judge")?;
    let source = format!("crates/{name}/src/lib.rs");
    let manifest = format!("crates/{name}/Cargo.toml");
    let path = dir.path.join(&manifest);
    let change = changes(&[&source], true, false);
    let check = || {
        judge::run(
            &dir.path,
            &change,
            &mut |_, _, args, _| Err(format!("unexpected command: {args:?}")),
            Some("".as_ref()),
        )
        .map_err(|err| {
            assert_eq!(err.lines().rev().nth(1), Some("failed check: coverage setup"));
            read_log(&err)
        })
    };

    assert_eq!(check(), Ok("rti incomplete: no changed source files to cover or mutate".into()));
    dir.write(&source, "")?;
    assert!(check().unwrap_err().starts_with(&format!("failed to read `{}`:", path.display())));
    dir.write(&manifest, "[package]")?;
    assert_eq!(check(), Err(format!("missing package name in {}", path.display())));
    dir.write(&manifest, &format!("[package]\nname='{name}'"))?;
    assert!(check().unwrap_err().starts_with("invalid `LLVM_COV_TOOLCHAIN` value ``"));
    Ok(())
}

#[test]
fn stops_when_the_patch_or_xtask_copy_is_incomplete() -> Result<(), String> {
    check_patch_and_copy("sample")
}

pub(in crate::gate) fn check_patch_and_copy(name: &str) -> Result<(), String> {
    let dir = TestTempDir::new("judge")?;
    let source = format!("xtask/src/{name}.rs");
    dir.write("xtask/Cargo.toml", "[package]\nname='xtask'")?;
    dir.write(&source, "")?;
    let change = changes(&[&source], true, false);
    let scopes = judge::scopes(&dir.path, &change)?;
    let trial = |git: diff::GitRunner<'_>| {
        super::run(
            &dir.path,
            &change,
            &scopes,
            &mut |_, _, _, _| Err("unexpected cargo".into()),
            git,
        )
    };

    for (stop, command) in ["diff", "--others", "clone", "--cached"].iter().enumerate() {
        let mut calls = 0;
        let result = trial(&mut |_, args| {
            calls += 1;
            if calls == stop + 1 {
                assert!(args.contains(command));
                return Err(format!("git {command} failed"));
            }
            Ok(String::new())
        });
        assert_eq!(result, Err(format!("git {command} failed")));
        assert_eq!(calls, stop + 1);
    }

    let files = format!("{source}\0");
    let copy = trial(&mut |_, args| {
        if let ["clone", .., target] = args {
            fs::write(Path::new(target).join("xtask"), "occupied").unwrap();
        }
        Ok(if args.starts_with(&["ls-files", "--cached"]) { files.clone() } else { String::new() })
    });
    assert!(copy.unwrap_err().starts_with(&format!("cannot copy {source}:")));

    fs::remove_file(dir.path.join(&source)).unwrap();
    let patch = trial(&mut |_, args| {
        Ok(if args.starts_with(&["ls-files", "--others"]) { files.clone() } else { String::new() })
    });
    assert!(patch.unwrap_err().starts_with(&format!("{source}:")));
    Ok(())
}

#[test]
fn preserves_an_occupied_trial_path_and_removes_the_patch() -> Result<(), String> {
    check_trial_collision("existing")
}

pub(in crate::gate) fn check_trial_collision(contents: &str) -> Result<(), String> {
    let dir = TestTempDir::new("judge")?;
    let patch = super::write_temp_diff_file(&dir.path, b"")?;
    let patch_file = patch.path().to_owned();
    let occupied = patch_file.with_extension("trial");
    fs::write(&occupied, contents).unwrap();

    let error = super::Trial::new(patch).err().unwrap();

    assert!(error.starts_with(&format!("cannot create {}:", occupied.display())));
    assert!(!patch_file.exists());
    assert_eq!(fs::read_to_string(occupied).unwrap(), contents);
    Ok(())
}

#[test]
fn stops_on_mutant_listing_and_execution_errors() -> Result<(), String> {
    check_mutant_commands("missing cargo mutants", 1)
}

pub(in crate::gate) fn check_mutant_commands(detail: &str, code: i32) -> Result<(), String> {
    let dir = TestTempDir::new("judge")?;
    dir.write("crates/a/Cargo.toml", "[package]\nname='alpha'")?;
    dir.write(SOURCE, "")?;
    let change = changes(&[SOURCE], true, false);
    let scopes = judge::scopes(&dir.path, &change)?;
    let failed = format!("exit status: {code}\n\n{detail}");
    for (list, reason, expected) in [
        (Err(detail.to_owned()), detail, vec!["list"]),
        (Ok(output(code, detail)), failed.as_str(), vec!["list"]),
        (Ok(output(0, "src/lib.rs:1: replace + with -")), detail, vec!["list", "run"]),
    ] {
        let mut calls = Vec::new();
        let result = super::run(
            &dir.path,
            &change,
            &scopes,
            &mut |_, _, args, _| {
                if args.contains(&"--list") {
                    calls.push("list");
                    return list.clone();
                }
                calls.push("run");
                Err(detail.to_owned())
            },
            &mut |_, _| Ok(String::new()),
        );
        assert_eq!(result, Err(reason.to_owned()));
        assert_eq!(calls, expected);
    }
    Ok(())
}

/// `T-BUG-GIT-SETTING-HIDES-MUTATIONS`: cargo-mutants reads the new path after
/// `+++ b/`. Git settings change that prefix, and then it finds no mutations.
#[test]
fn a_git_setting_changes_the_paths_given_to_cargo_mutants() -> Result<(), String> {
    let dir = repository()?;
    dir.write(SOURCE, "#[ignore]\nfn old() {}\nfn new() -> bool { true }\n")?;
    let change = diff::inspect(&dir.path, &parse(&[])?)?;
    let scopes = judge::scopes(&dir.path, &change)?;
    let header = || {
        let mut headers = Vec::new();
        let mutations = super::run(
            &dir.path,
            &change,
            &scopes,
            &mut |_, _, args, _| {
                assert!(args.contains(&"--list"));
                let patch = fs::read_to_string(args[2]).unwrap();
                headers.extend(
                    patch.lines().filter(|line| line.starts_with("+++ ")).map(str::to_owned),
                );
                Ok(output(0, ""))
            },
            &mut diff::git,
        )?;
        assert_eq!(mutations, 0);
        Ok::<_, String>(headers)
    };

    diff::git(&dir.path, &["config", "diff.mnemonicPrefix", "false"])?;
    assert_eq!(header()?, ["+++ b/crates/a/src/lib.rs"]);
    diff::git(&dir.path, &["config", "diff.mnemonicPrefix", "true"])?;
    assert_eq!(header()?, ["+++ w/crates/a/src/lib.rs"]);
    diff::git(&dir.path, &["config", "diff.mnemonicPrefix", "false"])?;
    diff::git(&dir.path, &["config", "diff.dstPrefix", "new/"])?;
    assert_eq!(header()?, ["+++ new/crates/a/src/lib.rs"]);
    Ok(())
}

pub(in crate::gate) fn check_routing(name: &str) -> Result<(), String> {
    let dir = repository()?;
    let root = &dir.path;
    let envs = [("PROPTEST_RNG_SEED".into(), "0".into())];
    let env = invoke(root, GateKind::Coverage, "env", &[], &envs, std::env::current_exe)?;
    assert!(String::from_utf8_lossy(&env.stdout).contains("PROPTEST_RNG_SEED=0"));
    for path in ["crates/a/Cargo.toml", "crates/a/tests/property/a.rs", "xtask/tests/unit/a.rs"] {
        let change = changes(&[path], false, false);
        for code in [1, 2] {
            let result = execute(root, &change, Level::Publishable, &mut |_, program, args, _| {
                assert!(!matches!(args[0], "llvm-cov" | "mutants"));
                Ok(if program == "rti" { output(code, INCOMPLETE) } else { output(0, "") })
            });
            if code == 1 {
                assert!(read_log(&result.unwrap_err()).contains("watcher stopped"));
            } else {
                assert!(result?.last().unwrap().contains("no changed source files"));
            }
        }
    }
    dir.write("xtask/Cargo.toml", "[package]\nname='xtask'")?;
    dir.write(TOOL, &format!("fn {name}() {{}}\n"))?;
    dir.write(
        "crates/a/Cargo.toml",
        "[package]\nname='alpha'\n[features]\nrouting=[]\n[[test]]\nname='property'",
    )?;
    dir.write(SOURCE, "#[ignore]\nfn old() {}\nfn new() {}\n")?;
    dir.write("crates/b/Cargo.toml", "[package]\nname='beta'")?;
    dir.write(OTHER_SOURCE, "fn other() {}")?;
    fs::remove_dir_all(root.join("apps/b")).unwrap();
    let change = diff::inspect(root, &parse(&[])?)?;
    let mut skipped: Value = serde_json::from_str(COMPLETE).unwrap();
    skipped["skipped"] = json!([{"path": TOOL, "reason": "standalone package"}]);
    let skipped = skipped.to_string();
    let mut stages = Vec::new();
    let lines = execute(root, &change, Level::Publishable, &mut |_, program, args, envs| {
        if program == "rti" {
            return Ok(output(0, &skipped));
        }
        if args[0] == "llvm-cov" {
            stages.push(args[1].to_owned());
            assert_eq!(envs[0].0, "RUSTUP_TOOLCHAIN");
            let nextest = args[1] == "nextest";
            let standalone = args.contains(&"xtask/Cargo.toml");
            for (key, value) in [
                ("CARGO_UNSTABLE_FEATURE_UNIFICATION", "true"),
                ("CARGO_RESOLVER_FEATURE_UNIFICATION", "workspace"),
            ] {
                assert_eq!(
                    envs.iter().find(|(name, _)| name == key).map(|(_, value)| value.as_os_str()),
                    (nextest && !standalone).then_some(OsStr::new(value))
                );
            }
            assert!(!args.contains(&"--features"));
            if nextest {
                if !standalone {
                    assert!(args.windows(2).any(|w| w == ["-p", "alpha"]));
                    assert!(args.windows(2).any(|w| w == ["-p", "beta"]));
                }
                assert!(args.contains(&"--branch"));
                let filter = args.windows(2).find(|w| w[0] == "-E").unwrap()[1];
                assert_eq!(filter.contains("binary(=property)"), !standalone);
                assert_eq!(
                    envs.contains(&("PROPTEST_RNG_SEED".into(), "0".into())),
                    !filter.starts_with("not")
                );
            }
            assert!(!args.contains(&"--summary-only"));
            return Ok(output(0, &report()));
        }
        if args[0] == "mutants" {
            assert!(args.contains(&"--list"));
            assert!(args.contains(&"--all-features"));
            assert!(!args.contains(&"--features"));
            assert!(!args.contains(&"--timeout"), "a fixed limit also ends the baseline");
            assert!(args.windows(2).any(|w| w == ["--minimum-test-timeout", "180"]));
            assert!(args.windows(2).any(|w| w == ["--timeout-multiplier", "3"]));
            assert!(args.windows(2).any(|w| w == ["--test-tool", "nextest"]));
            assert_eq!(args[1], "--in-diff");
            let diff = fs::read_to_string(args[2]).unwrap();
            if args.contains(&"xtask") {
                assert!(args.contains(&"--in-place"));
                let copy = Path::new(args[args.iter().position(|a| *a == "--dir").unwrap() + 1]);
                assert_ne!(copy, root.join("xtask"));
                assert!(copy.join("../Cargo.toml").is_file());
                assert!(diff.contains("+++ b/src/main.rs"));
                assert!(diff.contains(&format!("+fn {name}()")));
            } else {
                assert!(args.windows(2).any(|w| w == ["-j", "3"]));
                assert!(args.contains(&"alpha"));
                assert!(diff.contains("+fn new()"));
            }
            stages.push("list".into());
        }
        Ok(output(0, ""))
    })?;
    assert_eq!(stages, [["clean", "nextest", "report"].repeat(4), vec!["list"; 2]].concat());
    assert!(lines.last().unwrap().contains("cargo mutants: no mutations"));
    Ok(())
}

pub(in crate::gate) fn check_gaps(line: u64) -> Result<(), String> {
    let dir = repository()?;
    let change = changes(&[SOURCE], false, false);
    let source = dir.path.join(SOURCE);
    let copy = |hits_at_seven, hits_at_line| {
        json!({"filenames":[source],"regions":[
            [6,1,line,3,1,0,0,0],
            [7,1,7,3,hits_at_seven,0,0,0],
            [line,1,line,3,hits_at_line,0,0,0]
        ],"branches":[]})
    };
    let better = copy(1, 0);
    let worse = copy(0, 0);
    // A tie keeps the first copy. The two copies miss different lines.
    let tied = copy(0, 1);
    let gap = |first: &Value, second: &Value| {
        json!({"data":[{
            "files":[file("other.rs",0),file(source.to_str().unwrap(),0)],
            "functions":[
                {"filenames":["other.rs"],"regions":[[1,1,1,2,0,0,0,0]],"branches":[]},
                {"filenames":[],"regions":[],"branches":[]},
                first, second,
                {"filenames":[source],"regions":[[2,1,5,2,3,0,0,0]],"branches":[
                    [3,1,3,2,0,2,0,0,4],[4,1,4,2,1,0,0,0,4],[5,1,5,2,1,2,0,0,4]
                ]}
            ]
        }]})
        .to_string()
    };
    let expected = format!(
        "uncovered {SOURCE}:3, {SOURCE}:4, {SOURCE}:{line} (regions=1, functions=1, lines=1, branches=1)"
    );
    let other = json!({"data":[{"files":[file("other.rs",1)],"functions":[]}]}).to_string();
    let missing = format!("no llvm-cov data for {SOURCE}:1");
    for (suite, body, reason) in [
        ("fixed", gap(&better, &worse), expected.as_str()),
        ("property", gap(&worse, &better), &expected),
        ("fixed", gap(&better, &tied), &expected),
        ("property", other, &missing),
        ("property", "{}".into(), "invalid llvm-cov"),
        ("fixed", r#"{"data":[]}"#.into(), &missing),
        ("fixed", String::new(), "missing cargo llvm-cov"),
    ] {
        let mut current = "fixed";
        let err = execute(&dir.path, &change, Level::Publishable, &mut |_, program, args, envs| {
            assert_ne!(args[0], "mutants");
            if program == "rti" {
                return Ok(output(2, INCOMPLETE));
            }
            if envs.contains(&("PROPTEST_RNG_SEED".into(), "0".into())) {
                current = "property";
            }
            if args.starts_with(&["llvm-cov", "report"]) && current == suite {
                return Ok(if body.is_empty() {
                    output(1, "missing cargo llvm-cov")
                } else {
                    output(0, &body)
                });
            }
            Ok(output(0, &report()))
        })
        .unwrap_err();
        assert_eq!(
            err.lines().rev().nth(1),
            Some(format!("failed check: {suite} coverage").as_str())
        );
        assert!(err.contains(reason), "{err}");
        assert!(!err.contains("other.rs"));
        assert!(read_log(&err).contains(reason));
    }
    Ok(())
}

/// One measured file does not vouch for another changed file.
#[test]
fn asks_for_coverage_of_each_changed_file() -> Result<(), String> {
    check_unmeasured("more")
}

pub(in crate::gate) fn check_unmeasured(name: &str) -> Result<(), String> {
    let dir = repository()?;
    dir.write(SOURCE, "#[ignore]\nfn old() {}\nfn new() {}\n")?;
    let decl = "crates/a/src/declarations.rs";
    dir.write(
        decl,
        "mod core; use core::A; struct B; trait T { fn required(); }
        #[derive(thiserror::Error)] enum Error { Failure }
        macro_rules! generate { () => { fn generated() {} }; }
        const _: () = assert!(true);
        const _: &str = stringify!(fn ignored() {});
        const _: () = { assert!(true); };",
    )?;
    let proofs = "crates/a/src/proofs.rs";
    dir.write(proofs, "#![cfg(verus_keep_ghost)]\nverin::verus! { proof fn lemma() {} }")?;
    let missing = [
        ("bare_cfg.rs", "#![cfg]\nverus! { proof fn lemma() {} }"),
        ("bracket_cfg.rs", "#![cfg[verus_keep_ghost]]\nverus! { proof fn lemma() {} }"),
        ("closure.rs", "const F: fn() = || {};"),
        ("compound_cfg.rs", "#![cfg(all(verus_keep_ghost))]\nverus! { proof fn lemma() {} }"),
        ("default.rs", "trait T { fn body() {} fn required(); }"),
        ("foreign_macro.rs", "extern \"C\" { declare!(); }"),
        ("impl.rs", "impl A { fn body() {} }"),
        ("impl_macro.rs", "impl A { generate!(); }"),
        ("include.rs", "include!(\"generated.rs\");"),
        ("invalid.rs", "fn invalid;"),
        ("macro_call.rs", "generate!();"),
        ("macro_rules_call.rs", "macro_rules!();"),
        ("more.rs", &format!("#[cfg(target_os = \"none\")] mod other {{ fn {name}() {{}} }}")),
        ("nested_cfg.rs", "mod m { #![cfg(verus_keep_ghost)] fn body() {} }"),
        ("other_cfg.rs", "#![cfg(other)]\nverus! { proof fn lemma() {} }"),
        ("other_inner.rs", "#![doc = \"verus_keep_ghost\"]\nfn body() {}"),
        ("outer_cfg.rs", "#[cfg(verus_keep_ghost)] fn body() {}"),
        ("trait_macro.rs", "trait T { generate!(); }"),
        ("trait_signature.rs", "trait T { fn required(_: [u8; { fn helper() {} 1 }]); }"),
        ("verin.rs", "#[verin::domain] struct B(u8);"),
        ("verin_cfg_attr.rs", "#[cfg_attr(unix, verin::domain)] struct B(u8);"),
        ("verin_imported.rs", "use verin::domain; #[domain] struct B(u8);"),
        ("verin_raw.rs", "#[r#verin::domain] struct B(u8);"),
        ("verin_renamed.rs", "use verin as v; #[v::domain] struct B(u8);"),
        ("verus_closure.rs", "verus! { pub const F: fn() = || {}; }"),
        ("verus_proof.rs", "verin::verus! { proof fn lemma() {} }"),
    ];
    for (file, source) in missing {
        dir.write(&format!("crates/a/src/{file}"), source)?;
    }
    let change = diff::inspect(&dir.path, &parse(&[])?)?;

    let error = execute(&dir.path, &change, Level::Publishable, &mut |_, program, args, _| {
        if program == "rti" {
            return Ok(output(2, INCOMPLETE));
        }
        if args == ["verus"] {
            return Ok(output(0, "verus floor: alpha"));
        }
        if args[0] == "mutants" {
            return Err("coverage passed".into());
        }
        Ok(output(0, &report()))
    })
    .unwrap_err();

    let locations = missing.map(|(file, _)| format!("crates/a/src/{file}:1"));
    assert_eq!(read_log(&error), format!("no llvm-cov data for {}", locations.join(", ")));

    let empty = br#"{"data":[]}"#;
    assert_eq!(judge::check_coverage(&dir.path, &BTreeSet::from([decl, proofs]), empty), Ok(()));
    assert_eq!(
        judge::check_coverage(&dir.path, &BTreeSet::from([decl, "gone.rs"]), empty),
        Err("no llvm-cov data for gone.rs:1".into())
    );
    Ok(())
}

pub(in crate::gate) fn check_mutations(line: u64) -> Result<(), String> {
    let dir = repository()?;
    dir.write(SOURCE, "#[ignore]\nfn old() {}\nfn new() {}\n")?;
    let change = diff::inspect(&dir.path, &parse(&[])?)?;
    let mutation = |column| format!("{SOURCE}:{line}:{column}: replace | with ^");
    let name = mutation(7);
    let trial = |listed: &str, code, contents: &str, log: &str| {
        let mut ran = false;
        let mut trial_dir = None;
        let result = execute(&dir.path, &change, Level::Publishable, &mut |_, program, args, _| {
            if program == "rti" {
                return Ok(output(2, INCOMPLETE));
            }
            if args[0] != "mutants" {
                return Ok(output(0, &report()));
            }
            let output_dir = Path::new(args[args.iter().position(|a| *a == "-o").unwrap() + 1]);
            if args.contains(&"--list") {
                assert!(output_dir.is_dir());
                trial_dir = Some(output_dir.to_owned());
                return Ok(output(0, listed));
            }
            ran = true;
            let path = output_dir.join("mutants.out");
            fs::create_dir(&path).unwrap();
            if !contents.is_empty() {
                fs::write(path.join("outcomes.json"), contents).unwrap();
            }
            fs::write(path.join("trial.log"), log).unwrap();
            Ok(output(code, "cargo mutants output"))
        });
        assert_eq!(ran, listed.lines().count() <= 100);
        let trial_dir = trial_dir.unwrap();
        assert!(!trial_dir.try_exists().unwrap(), "trial directory remains: {trial_dir:?}");
        result.inspect_err(|err| {
            read_log(err);
        })
    };
    let outcome = |name: &str, summary: &str| {
        json!({
            "scenario":{"Mutant":{"name":name}},
            "summary":summary,
            "log_path":"trial.log"
        })
    };
    let baseline = json!({"scenario":"Baseline","summary":"Success"});
    let report = |summary: &str| json!({"outcomes":[baseline,outcome(&name, summary)]}).to_string();
    let passed = trial(&name, 0, &report("CaughtMutant"), "")?;
    assert!(passed.last().unwrap().contains("1 mutations passed"));
    trial(&name, 0, &report("Unviable"), "")?;
    trial(&name, 3, &report("Timeout"), "other\n  FAIL [1s] example")?;

    let names: Vec<_> = (1..=100).map(mutation).collect();
    let outcomes: Vec<_> = names.iter().map(|name| outcome(name, "CaughtMutant")).collect();
    let listed = names.join("\n");
    let passed = trial(&listed, 0, &json!({"outcomes":outcomes}).to_string(), "")?;
    assert!(passed.last().unwrap().ends_with("cargo mutants: 100 mutations passed"));
    let over_limit = format!("{listed}\n{}", mutation(101));

    let timeout = report("Timeout");
    let survivor = trial(&name, 2, &report("MissedMutant"), "").unwrap_err();
    assert_eq!(survivor.lines().rev().nth(1), Some("failed check: cargo mutants"));
    assert!(survivor.contains(&name) && survivor.contains("rewrite"), "{survivor}");
    let no_log =
        json!({"outcomes":[{"scenario":{"Mutant":{"name":name}},"summary":"Timeout"}]}).to_string();
    for (list, code, contents, reason) in [
        (over_limit.as_str(), 0, "", "found 101 mutations, limit 100"),
        (&name, 4, "", "exit status: 4"),
        (&name, 0, "", "cannot read"),
        (&name, 0, "bad", "invalid cargo mutants"),
        (&name, 0, "{}", "missing mutation outcomes"),
        (
            &name,
            0,
            r#"{"outcomes":[{"scenario":"Baseline","summary":"Failure"}]}"#,
            "missing mutation name",
        ),
        (&name, 0, r#"{"outcomes":[]}"#, "missing mutation result"),
        ("other", 0, &report("CaughtMutant"), "unexpected mutation"),
        (&name, 2, &report("CaughtMutant"), "inconsistent"),
        (&name, 3, &no_log, "missing timeout log"),
        (&name, 3, &timeout.replace("trial.log", "absent.log"), "/absent.log:"),
        (&name, 3, &timeout, "timeout without a failing test"),
        (&name, 0, &report("Failure"), "incomplete mutation"),
    ] {
        let err = trial(list, code, contents, "test mentions FAIL here").unwrap_err();
        assert!(err.contains(reason), "{err}");
    }
    Ok(())
}
