use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Output};

use super::diff::{self, Changes};
use crate::domain::FullGitSha;
use crate::tests::TestTempDir;

pub(super) fn changes(paths: &[&str], dirty: bool, proofs: bool) -> Changes {
    Changes {
        paths: paths.iter().map(ToString::to_string).collect(),
        base: FullGitSha::try_new("a".repeat(40)).unwrap(),
        dirty,
        proofs,
    }
}

pub(super) fn output(code: i32, stdout: &str) -> Output {
    Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
    }
}

pub(super) fn repository() -> Result<TestTempDir, String> {
    let dir = TestTempDir::new("gate")?;
    let git = |args: &[&str]| diff::git(&dir.path, args);
    git(&["init", "-q"])?;
    git(&["config", "user.email", "fixture@example.org"])?;
    git(&["config", "user.name", "Gate fixture"])?;
    git(&["config", "commit.gpgsign", "false"])?;
    dir.write("Cargo.toml", "[workspace]\nmembers = ['crates/*', 'apps/*']\n")?;
    dir.write("crates/a/Cargo.toml", "[package]\nname='alpha'\n[features]\nserde=[]\n")?;
    dir.write("crates/a/src/lib.rs", "#[ignore]\nfn old() {}\n")?;
    dir.write("apps/b/Cargo.toml", "[package]\nname='beta'\n")?;
    git(&["add", "."])?;
    git(&["commit", "-qm", "Fixture base"])?;
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    Ok(dir)
}

// A previous run with the same PID can leave a log at any serial number.
pub(super) fn log_dir() -> std::path::PathBuf {
    thread_local! {
        static LOGS: TestTempDir = TestTempDir::new("gate-logs").unwrap();
    }
    LOGS.with(|dir| dir.path.clone())
}

pub(super) fn read_log(message: &str) -> String {
    let (_, path) = message.rsplit_once("full output: ").expect(message);
    assert_eq!(std::path::Path::new(path).parent(), Some(log_dir().as_path()));
    let body = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    body
}

/// A base that is not part of the branch stops every level before a check.
pub(super) fn check_non_ancestor(branch: &str) -> Result<(), String> {
    let dir = repository()?;
    let git = |args: &[&str]| diff::git(&dir.path, args);
    git(&["checkout", "-qB", branch])?;
    git(&["commit", "--allow-empty", "-qm", "Add other change"])?;
    let sha = git(&["rev-parse", "HEAD"])?;
    git(&["checkout", "-q", "--detach", "HEAD^"])?;
    // At first the base is ahead of HEAD, then both have commits of their own.
    for message in ["Add current change", "Add next change"] {
        for level in ["provisional", "publishable"] {
            let args = [format!("--level={level}"), format!("--base={branch}")];
            let error = super::run(&dir.path, &args).unwrap_err();
            assert!(error.contains("forbidden additions / diff"));
            assert!(error.contains("not an ancestor of `HEAD`"));
            assert!(read_log(&error).contains(sha.trim()));
        }
        git(&["commit", "--allow-empty", "-qm", message])?;
    }
    let earlier = super::parse(&["--base=HEAD~2".to_owned()])?;
    let base = diff::inspect(&dir.path, &earlier)?.base;
    assert_eq!(base.as_str(), git(&["rev-parse", "HEAD~2"])?.trim());
    Ok(())
}

/// Check the Git and filesystem boundaries with a disposable checkout.
pub(super) fn check_inputs(name: &str) -> Result<(), String> {
    use super::{Level, execute, failure_at, invoke, parse, run};
    use crate::domain::GateKind;

    let dir = repository()?;
    let root = &dir.path;
    let git = |args: &[&str]| diff::git(root, args);
    let source = format!("{name}.rs");
    let inspect = |delta| diff::inspect_rust(root, &source, delta, false);
    assert!(inspect(None).is_err());
    assert_eq!(inspect(Some("@@ -1 +0,0 @@\n-verin::verus! {}")), Ok(true));
    assert_eq!(inspect(Some("@@ -1 +0,0 @@\n-verus! {}")), Ok(true));
    assert_eq!(inspect(Some("@@ -1 +0,0 @@\n-fn old() {}")), Ok(false));
    assert_eq!(inspect(Some("@@ -1 +0,0 @@\n-fn broken(")), Ok(true));
    assert!(diff::inspect_rust(root, "crates", None, false).is_err());
    dir.write(&source, "fn broken(")?;
    assert!(inspect(None).is_err());
    dir.write(&source, "#[unsafe(no_mangle)] fn exported() {}")?;
    assert_eq!(inspect(None), Err(format!("{source}:1 adds unsafe")));
    dir.write(
        &source,
        "quote! { #(verus::item)* #+ #[] #[::path] #[cfg_attr] #[cfg_attr = value] }",
    )?;
    assert_eq!(inspect(None), Ok(false));
    dir.write(&source, "#[cfg_attr(feature = \"demo\", doc(hidden), ignore)] fn f() {}")?;
    assert_eq!(inspect(None), Err(format!("{source}:1 adds ignore")));
    for code in ["verus! {}", "#[verifier::proof] fn helper() {}"] {
        dir.write(&source, code)?;
        assert_eq!(inspect(None), Ok(true));
    }
    dir.write(
        &source,
        "#[coverage(on)] fn f() { ignore(); allow(); should_panic(); coverage(); }",
    )?;
    assert_eq!(inspect(None), Ok(false));
    assert_eq!(inspect(Some("@@ -1 +0,0 @@\n-#[verifier::proof]")), Ok(true));
    dir.write(&source, "#[should_panic(expected = \"test\")] fn repro() {}")?;
    assert_eq!(diff::inspect_rust(root, &source, None, true), Ok(false));

    std::fs::write(root.join("bytes"), [0xff]).unwrap();
    git(&["add", "bytes"])?;
    assert!(git(&["show", ":bytes"]).is_err());
    let invalid = run(root, &["--base=no-such-branch".into()]).unwrap_err();
    assert!(read_log(&invalid).contains("git rev-parse"));
    let invalid = run(root, &["--allow-should-panic=yes".into()]).unwrap_err();
    assert!(read_log(&invalid).contains("unknown or duplicate"));
    for arg in ["--base=-bad", "--level=bad", "--level", "--base"] {
        assert!(parse(&[arg.into()]).is_err());
    }
    for arg in ["--level=publishable", "--allow-should-panic"] {
        assert!(parse(&[arg.into(), arg.into()]).is_err());
    }
    for header in ["@@ bad", "@@ -0 +x", "@@ -0 +1,x"] {
        assert!(diff::added_lines(header).is_err());
    }
    let diff = changes(&["apps/unknown/src/main.rs"], false, false);
    let error =
        execute(root, &diff, Level::Publishable, &mut |_, _, _, _| Ok(output(0, ""))).unwrap_err();
    assert!(read_log(&error).contains("no workspace package"));
    let diff = changes(&["crates/a/src/lib.rs"], false, false);
    dir.write("crates/a/Cargo.toml", "[package]")?;
    let error =
        execute(root, &diff, Level::Publishable, &mut |_, _, _, _| Ok(output(0, ""))).unwrap_err();
    assert!(read_log(&error).contains("missing package name"));
    let error = failure_at("nextest", "start\n   FAIL case", None, root);
    assert!(
        error.starts_with("nextest:    FAIL case\nfailed check: nextest\ncannot save output: ")
    );
    for cmd in ["cargo test\nother", &"x".repeat(513)] {
        let error = super::failure_with("lint", name, Some(cmd));
        assert_eq!(error.lines().rev().nth(1), Some("failed check: lint"));
        assert_eq!(read_log(&error), name);
    }
    let segment = "x".repeat((500 - format!("full output: {}/", root.display()).len()) / 3);
    let long = root.join(&segment).join(&segment);
    std::fs::create_dir_all(&long).unwrap();
    let prefix = format!("full output: {}/", long.display());
    let file = "x".repeat(500 - prefix.len());
    let error = failure_at("lint", name, None, &long.join(&file));
    assert_eq!(error.lines().last(), Some(format!("{prefix}{file}").as_str()));
    let error = failure_at("lint", name, None, &long.join(format!("{file}x")));
    assert!(error.ends_with("failed check: lint\nsee docs/verification.md"));

    let broken = root.join("bad:path");
    dir.write("bad:path/.tools/verus-x86-linux/cargo-verus", "")?;
    let err =
        invoke(&broken, GateKind::Mutation, "rti", &[], &[], std::env::current_exe).unwrap_err();
    assert!(err.contains("cannot add Verus to PATH"));
    assert!(crate::verus_runner::checkout_verus_dir(root).is_none());
    assert!(
        invoke(root, GateKind::Verus, "env", &[], &[], std::env::current_exe)?.status.success()
    );
    // A missing executable must fail before the first test.
    assert!(invoke(root, GateKind::Test, "./missing", &[], &[], std::env::current_exe).is_err());
    Ok(())
}

/// The caller's choice of Verus reaches a command of xtask unchanged. Other
/// programs do not look for Verus and get the one of the checkout.
pub(super) fn check_verus_settings(chosen: &str) -> Result<(), String> {
    use super::invoke;
    use crate::domain::GateKind;

    let dir = TestTempDir::new("gate-verus")?;
    dir.write(".tools/verus-x86-linux/cargo-verus", "")?;
    let tools = dir.path.join(".tools/verus-x86-linux");
    let envs = [("VERUS_BIN_DIR".into(), chosen.into())];
    for kind in [GateKind::Verus, GateKind::Mutation] {
        let xtask = invoke(&dir.path, kind, "xtask", &[], &envs, || Ok("env".into()))?;
        let vars = String::from_utf8_lossy(&xtask.stdout).into_owned();
        assert!(vars.lines().any(|line| line == format!("VERUS_BIN_DIR={chosen}")));
        assert!(!vars.contains(&*tools.to_string_lossy()));

        let other = invoke(&dir.path, kind, "env", &[], &envs, std::env::current_exe)?;
        let vars = String::from_utf8_lossy(&other.stdout).into_owned();
        assert!(vars.contains(&format!("PATH={}:", tools.display())));
        for (name, path) in [("VERUS_BIN_DIR", tools.clone()), ("VERUS_Z3_PATH", tools.join("z3"))]
        {
            let expected = format!("{name}={}", path.display());
            assert!(vars.lines().any(|line| line == expected));
        }
    }
    Ok(())
}

pub(super) fn check_discovery_failures(path: &str) -> Result<(), String> {
    use super::{Level, cargo_commands, invoke, parse, plan, rti_fallback};
    use crate::domain::GateKind;

    let dir = TestTempDir::new("gate-queries")?;
    let root = &dir.path;
    let options = parse(&[])?;
    let revision = "c".repeat(40);
    let tracked = format!("{path}.rs\0");
    let based = parse(&["--base=HEAD".to_owned()])?;
    let rest = [&*tracked, "", "@@ -1 +0,0 @@", ""];
    for (options, first) in [(&options, vec![&*revision]), (&based, vec![&*revision, &*revision])] {
        let responses = [first, rest.to_vec()].concat();
        for stop in 0..responses.len() {
            let mut seen = 0;
            let result = diff::inspect_with(root, options, &mut |_, _| {
                let index = seen;
                seen += 1;
                if index == stop {
                    Err("git failed".into())
                } else {
                    Ok(responses[index].to_owned())
                }
            });
            assert_eq!(result.err().as_deref(), Some("git failed"));
            assert_eq!(seen, stop + 1);
        }
    }
    assert!(diff::inspect_with(root, &options, &mut |_, _| Ok("bad sha".to_owned())).is_err());
    assert!(diff::inspect_rust(root, path, Some("@@ malformed"), false).is_err());
    let missing = root.join("missing");
    let bad = invoke(&missing, GateKind::Mutation, "rti", &[], &[], std::env::current_exe);
    assert!(bad.unwrap_err().contains("cannot run rti"));
    assert!(diff::git(&missing, &["status"]).unwrap_err().contains("cannot run git"));
    let no_binary =
        invoke(root, GateKind::FmtCheck, "xtask", &[], &[], || Err(std::io::Error::other("gone")));
    assert_eq!(no_binary.unwrap_err(), "cannot locate xtask: gone");
    let report = output(2, r#"{"status":"incomplete","error":"watch failed"}"#);
    assert!(rti_fallback(&report, true).is_err());
    assert!(rti_fallback(&output(0, r#"{"status":"incomplete"}"#), true).is_err());

    let packages = plan(Level::Publishable, &changes(&["Cargo.toml"], true, false)).packages;
    assert!(cargo_commands(root, &packages, false).is_err());
    dir.write("Cargo.toml", "[workspace]")?;
    assert!(cargo_commands(root, &packages, true).is_err());
    dir.write("Cargo.toml", "[workspace]\nmembers=['crates/a']")?;
    dir.write("crates/a/Cargo.toml", "invalid")?;
    assert!(cargo_commands(root, &packages, false).is_err());
    Ok(())
}

pub(super) const FAST: &str = r#"{"status":"passed","scope":[{"file":"src/lib.rs","function":"f"}],"tests":{"passed":true,"unit_tests":1,"property_tests":1}}"#;

pub(super) const COMPLETE: &str = r#"{
    "status":"passed",
    "scope":[{"file":"src/lib.rs","function":"f"}],
    "coverage":[{"file":"src/lib.rs","function":"f","passed":true}],
    "mutants":[{"file":"src/lib.rs","function":"f","closed":true}]
}"#;

pub(super) fn check_rti_evidence(name: &str) {
    use super::{RtiVerdict, rti_fallback};
    use serde_json::{Value, json};

    let mut receipt: Value = serde_json::from_str(COMPLETE).unwrap();
    for key in ["file", "function"] {
        for section in ["coverage", "mutants", "scope"] {
            let mut partial = receipt.clone();
            partial[section][0][key] = json!(name);
            assert!(rti_fallback(&output(0, &partial.to_string()), false).is_err());
            partial[section][0][key] = Value::Null;
            assert!(rti_fallback(&output(0, &partial.to_string()), false).is_err());
        }
    }
    for (section, field) in [("coverage", "passed"), ("mutants", "closed")] {
        let mut partial = receipt.clone();
        partial[section][0][field] = json!(false);
        assert!(rti_fallback(&output(0, &partial.to_string()), false).is_err());
        partial[section] = Value::Null;
        assert!(rti_fallback(&output(0, &partial.to_string()), false).is_err());
    }
    receipt["mutants"] = json!([]);
    assert!(rti_fallback(&output(0, &receipt.to_string()), false).is_err());
    receipt["zero_mutant_functions"] = receipt["scope"].clone();
    assert_eq!(rti_fallback(&output(0, &receipt.to_string()), false), Ok(RtiVerdict::Passed));
    for key in ["unit_tests", "property_tests", "passed"] {
        let mut fast: Value = serde_json::from_str(FAST).unwrap();
        fast["tests"][key] = json!(0);
        assert!(rti_fallback(&output(0, &fast.to_string()), true).is_err());
    }
    let manifest = r#"{"status":"passed","scope":[{}],"skipped":[{"path":"xtask/Cargo.toml"}]}"#;
    assert_eq!(
        rti_fallback(&output(0, manifest), true),
        Ok(RtiVerdict::Fallback("RTI skipped Rust changes"))
    );
    let unselected = r#"{"status":"incomplete","error":"no selected functions or declarations"}"#;
    assert_eq!(
        rti_fallback(&output(2, unselected), true),
        Ok(RtiVerdict::Fallback("RTI could not select tests"))
    );
    let failed = r#"{"status":"incomplete","error":"changed test module failed to compile"}"#;
    assert!(rti_fallback(&output(2, failed), true).is_err());
    let unexplained = r#"{"status":"passed","scope":[],"skipped":[{"path":"src/lib.rs"}]}"#;
    assert!(rti_fallback(&output(0, unexplained), false).is_err());
    for body in [
        r#"{"status":"passed","scope":[],"foundation_checks":["cargo check"]}"#,
        r#"{"status":"passed","scope":[],"skipped":[{"path":"xtask/src/main.rs","reason":"non-workspace Cargo package"}]}"#,
    ] {
        assert_eq!(rti_fallback(&output(0, body), false), Ok(RtiVerdict::NoFunctions));
    }
}

pub(super) fn check_proof_and_test_reports(path: &str) -> Result<(), String> {
    use super::{Level, execute};
    use std::path::Path;

    let change = changes(&[path], true, true);
    let missing = execute(Path::new("."), &change, Level::Publishable, &mut |_, _, _, _| {
        Err("cannot locate xtask".to_owned())
    });
    assert_eq!(read_log(&missing.unwrap_err()), "cannot locate xtask");
    let empty = execute(Path::new("."), &change, Level::Publishable, &mut |_, _, _, _| {
        Ok(output(0, "verus: no crates"))
    });
    assert_eq!(
        read_log(&empty.unwrap_err()),
        "no Verus results\nexit status: 0\n\nverus: no crates"
    );

    let passed = execute(Path::new("."), &change, Level::Publishable, &mut |_, _, args, _| {
        Ok(output(
            0,
            if args == ["verus"] {
                "verus floor: xtask"
            } else {
                r#"{"status":"passed","scope":[],"foundation_checks":["cargo check"]}"#
            },
        ))
    })?;
    assert_eq!(passed.last().unwrap(), "rti: no functions selected for coverage or mutation");
    Ok(())
}
