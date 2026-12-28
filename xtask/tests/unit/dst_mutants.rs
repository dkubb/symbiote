use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::atomic::AtomicU64;

use super::{
    DST_TEST_PACKAGE, DST_TEST_TARGET, DiffBaseSelection, DstMutantsConfig, ISOLATED_TARGET_SUBDIR,
    build_mutants_command_spec, format_command_spec, parse_args, run, write_diff_bytes,
    write_temp_diff_file, write_temp_diff_file_with,
};
use crate::domain::{
    DEFAULT_MUTANT_TIMEOUT_SECS, DstMutantsMode, GitBaseRef, MutantTimeoutSecs, MutantsPathFilter,
};

fn s(raw: &str) -> String {
    raw.to_owned()
}

#[test]
fn parses_defaults_and_all_supported_flag_forms() -> Result<(), String> {
    let defaults = parse_args(&[])?;
    assert_eq!(
        defaults,
        DstMutantsConfig {
            base: DiffBaseSelection::Auto,
            files: Vec::new(),
            timeout: MutantTimeoutSecs::default_timeout(),
            mode: DstMutantsMode::Run,
        }
    );
    assert_eq!(defaults.timeout.as_u16(), DEFAULT_MUTANT_TIMEOUT_SECS);

    let space_args = parse_args(&[
        s("--base"),
        s("origin/main"),
        s("--file"),
        s("crates/symbiote-runtime/src/coordinator.rs"),
        s("--file"),
        s("apps/symbiote/src/plan_runner/**"),
        s("--timeout"),
        s("45"),
        s("--list"),
    ])?;
    assert_eq!(
        space_args,
        DstMutantsConfig {
            base: DiffBaseSelection::Explicit(
                GitBaseRef::try_new(s("origin/main")).map_err(|e| e.to_string())?,
            ),
            files: vec![
                MutantsPathFilter::try_new(s("crates/symbiote-runtime/src/coordinator.rs"))
                    .map_err(|e| e.to_string())?,
                MutantsPathFilter::try_new(s("apps/symbiote/src/plan_runner/**"))
                    .map_err(|e| e.to_string())?,
            ],
            timeout: MutantTimeoutSecs::from_u16(45).ok_or("45s timeout must be valid")?,
            mode: DstMutantsMode::List,
        }
    );

    let eq_args = parse_args(&[
        s("--base=HEAD~1"),
        s("--file=crates/symbiote-kernel/src/state.rs"),
        s("--timeout=600"),
    ])?;
    assert_eq!(
        eq_args,
        DstMutantsConfig {
            base: DiffBaseSelection::Explicit(
                GitBaseRef::try_new(s("HEAD~1")).map_err(|e| e.to_string())?,
            ),
            files: vec![
                MutantsPathFilter::try_new(s("crates/symbiote-kernel/src/state.rs"))
                    .map_err(|e| e.to_string())?,
            ],
            timeout: MutantTimeoutSecs::from_u16(600).ok_or("600s timeout must be valid")?,
            mode: DstMutantsMode::Run,
        }
    );
    Ok(())
}

#[test]
fn rejects_missing_duplicate_invalid_and_unsupported_arguments() {
    let error_cases: &[(&[&str], &str)] = &[
        (&["--base"], "requires a Git revision"),
        (&["--base="], "invalid `--base`"),
        (&["--base", "--ext-diff"], "invalid `--base`"),
        (&["--base", "origin/main", "--base", "HEAD~1"], "duplicate `--base`"),
        (&["--base=origin/main", "--base=HEAD~1"], "duplicate `--base`"),
        (&["--file"], "requires a path or glob filter"),
        (&["--file="], "invalid `--file`"),
        (&["--file", "--in-place"], "invalid `--file`"),
        (&["--timeout"], "requires an integer seconds value"),
        (&["--timeout="], "invalid `--timeout`"),
        (&["--timeout", "abc"], "invalid `--timeout`"),
        (&["--timeout", "4"], "out-of-range `--timeout`"),
        (&["--timeout", "601"], "out-of-range `--timeout`"),
        (&["--timeout", "30", "--timeout", "60"], "duplicate `--timeout`"),
        (&["--timeout=30", "--timeout=60"], "duplicate `--timeout`"),
        (&["--list=true"], "unsupported dst-mutants argument"),
        (&["--in-place"], "unsupported dst-mutants argument"),
        (&["--package", "symbiote-kernel"], "unsupported dst-mutants argument"),
        (&["--test-workspace"], "unsupported dst-mutants argument"),
        (&["positional"], "unsupported dst-mutants argument"),
    ];

    for &(raw_args, expected_fragment) in error_cases {
        let owned: Vec<String> = raw_args.iter().map(|arg| (*arg).to_owned()).collect();
        let err = parse_args(&owned);
        assert!(
            err.as_ref().is_err_and(|msg| msg.contains(expected_fragment)),
            "expected `{expected_fragment}` for {raw_args:?}, got: {err:?}"
        );
    }
}

#[test]
fn builds_isolated_symbiote_sim_mutants_command_spec() -> Result<(), String> {
    let isolated_dir = Path::new("/repo/target").join(ISOLATED_TARGET_SUBDIR);
    let diff_path = isolated_dir.join("in-diff.patch");
    let config = DstMutantsConfig {
        base: DiffBaseSelection::Auto,
        files: vec![
            MutantsPathFilter::try_new(s("crates/symbiote-runtime/src/coordinator.rs"))
                .map_err(|e| e.to_string())?,
        ],
        timeout: MutantTimeoutSecs::from_u16(90).ok_or("90s timeout must be valid")?,
        mode: DstMutantsMode::List,
    };

    let spec = build_mutants_command_spec(
        OsStr::new("cargo"),
        &isolated_dir,
        &diff_path,
        &config,
        &[(OsString::from("EXTRA_KEY"), OsString::from("extra_val"))],
    );

    assert_eq!(spec.program, OsString::from("cargo"));
    assert_eq!(
        spec.args,
        vec![
            OsString::from("mutants"),
            OsString::from("--in-diff"),
            diff_path.as_os_str().to_os_string(),
            OsString::from("--test-package"),
            OsString::from(DST_TEST_PACKAGE),
            OsString::from("--test-tool"),
            OsString::from("nextest"),
            OsString::from("--cargo-test-arg=--test"),
            OsString::from(format!("--cargo-test-arg={DST_TEST_TARGET}")),
            OsString::from("--cap-lints"),
            OsString::from("true"),
            OsString::from("--copy-target"),
            OsString::from("false"),
            OsString::from("--timeout"),
            OsString::from("90"),
            OsString::from("--output"),
            isolated_dir.as_os_str().to_os_string(),
            OsString::from("--file"),
            OsString::from("crates/symbiote-runtime/src/coordinator.rs"),
            OsString::from("--list"),
        ]
    );
    assert_eq!(
        spec.envs,
        vec![
            (OsString::from("CARGO_TARGET_DIR"), isolated_dir.as_os_str().to_os_string()),
            (OsString::from("PROPTEST_DISABLE_FAILURE_PERSISTENCE"), OsString::from("1")),
            (OsString::from("EXTRA_KEY"), OsString::from("extra_val")),
        ]
    );

    let formatted = format_command_spec(&spec);
    assert!(formatted.contains("cargo mutants --in-diff"));
    assert!(formatted.contains("--test-package symbiote-sim"));
    assert!(formatted.contains("--cargo-test-arg=sim_scenarios"));
    assert!(formatted.contains("--list"));
    Ok(())
}

#[test]
fn write_temp_diff_file_cleans_up_on_drop_and_reports_dir_creation_errors() -> Result<(), String> {
    let base =
        std::env::temp_dir().join(format!("symbiote-dst-mutants-tmp-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    let isolated = base.join("target/dst-mutants");
    let created_path = {
        let temp = write_temp_diff_file(&isolated, b"diff --git a/a.rs b/a.rs\n")?;
        let path = temp.path().to_path_buf();
        assert!(path.is_file());
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        assert_eq!(bytes, b"diff --git a/a.rs b/a.rs\n");
        path
    };
    assert!(!created_path.exists(), "TempDiffFile must delete patch file on drop");

    let blocker = base.join("not-a-dir");
    std::fs::write(&blocker, b"file").map_err(|e| e.to_string())?;
    let err = write_temp_diff_file(&blocker, b"diff");
    assert!(err.is_err());

    // Pre-existing file triggers AlreadyExists retry and then exhaustion.
    let pid = std::process::id();
    let collision_dir = base.join("collisions");
    std::fs::create_dir_all(&collision_dir).map_err(|e| e.to_string())?;
    std::fs::write(collision_dir.join(format!("in-diff-{pid}-0.patch")), b"taken")
        .map_err(|e| e.to_string())?;
    let retry_counter = AtomicU64::new(0);
    let retried = write_temp_diff_file_with(
        &collision_dir,
        b"retry-ok",
        &retry_counter,
        2,
        write_diff_bytes,
    )?;
    assert_eq!(retried.path().file_name(), Some(OsStr::new(&format!("in-diff-{pid}-1.patch"))));
    drop(retried);

    let fail_write_counter = AtomicU64::new(100);
    let fail_write_err =
        write_temp_diff_file_with(&collision_dir, b"diff", &fail_write_counter, 1, |_, _, path| {
            Err(format!("injected write failure for `{}`", path.display()))
        });
    assert!(fail_write_err.as_ref().is_err_and(|msg| msg.contains("injected write failure")));

    std::fs::write(collision_dir.join(format!("in-diff-{pid}-1.patch")), b"taken")
        .map_err(|e| e.to_string())?;
    let exhaust_counter = AtomicU64::new(0);
    let exhaust_err =
        write_temp_diff_file_with(&collision_dir, b"diff", &exhaust_counter, 2, write_diff_bytes);
    assert!(exhaust_err.as_ref().is_err_and(|msg| msg.contains("exhausted temporary diff")));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let readonly_dir = base.join("readonly");
        std::fs::create_dir_all(&readonly_dir).map_err(|e| e.to_string())?;
        std::fs::set_permissions(&readonly_dir, std::fs::Permissions::from_mode(0o555))
            .map_err(|e| e.to_string())?;
        let perm_counter = AtomicU64::new(0);
        let perm_err =
            write_temp_diff_file_with(&readonly_dir, b"diff", &perm_counter, 1, write_diff_bytes);
        std::fs::set_permissions(&readonly_dir, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(
            perm_err.as_ref().is_err_and(|msg| msg.contains("failed to create temporary diff"))
        );
    }

    let mut failing_writer = FailingDiffWriter;
    let write_err = write_diff_bytes(&mut failing_writer, b"diff", Path::new("in-diff.patch"));
    assert!(write_err.as_ref().is_err_and(|msg| msg.contains("failed to write temporary diff")));

    let run_err = run(&base, &[s("--invalid-flag")]);
    assert!(run_err.as_ref().is_err_and(|msg| msg.contains("unsupported dst-mutants argument")));

    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn dst_mutants_is_never_wired_into_xtask_ci() -> Result<(), String> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let main_src = std::fs::read_to_string(manifest_dir.join("src/main.rs"))
        .map_err(|err| format!("failed to read xtask/src/main.rs: {err}"))?;
    let (_, ci_tail) = main_src
        .split_once("TaskCommand::Ci =>")
        .ok_or("missing TaskCommand::Ci match arm in xtask/src/main.rs")?;
    let (ci_arm, _) = ci_tail
        .split_once("pub(crate) const TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS")
        .ok_or("missing end of dispatch() in xtask/src/main.rs")?;
    assert!(
        !ci_arm.contains("dst_mutants"),
        "`dst-mutants` must remain strictly opt-in and never be wired into `cargo xtask ci`"
    );
    Ok(())
}

struct FailingDiffWriter;

impl std::io::Write for FailingDiffWriter {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("simulated disk full"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
mod subprocess_tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io::{self, Write as _};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::{DiffBaseSelection, capture_git_diff, resolve_diff_base, run_with_programs};
    use super::s;
    use crate::domain::GitBaseRef;

    static TEST_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(prefix: &str) -> Result<Self, String> {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            for _ in 0..64 {
                let seq = TEST_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let candidate = base.join(format!("symbiote-dst-mut-{prefix}-{pid}-{seq}"));
                match fs::create_dir(&candidate) {
                    Ok(()) => return Ok(Self { path: candidate }),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(err) => {
                        return Err(format!(
                            "failed to create temp dir `{}`: {err}",
                            candidate.display()
                        ));
                    }
                }
            }
            Err(format!("exhausted temp dir candidates for `{prefix}`"))
        }

        // Write and chmod the script inside a dedicated child process to avoid
        // Linux ETXTBSY across concurrent test threads.
        fn write_executable_script(&self, rel: &str, script: &str) -> Result<PathBuf, String> {
            let target = self.path.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("failed to create `{}`: {err}", parent.display()))?;
            }
            let mut child = Command::new("/bin/sh")
                .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "_"])
                .arg(&target)
                .stdin(Stdio::piped())
                .spawn()
                .map_err(|err| {
                    format!("failed to spawn script writer for `{}`: {err}", target.display())
                })?;
            {
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| format!("missing piped stdin for `{}`", target.display()))?;
                stdin.write_all(script.as_bytes()).map_err(|err| {
                    format!("failed to pipe script to `{}`: {err}", target.display())
                })?;
            }
            let status = child.wait().map_err(|err| {
                format!("failed to wait on script writer for `{}`: {err}", target.display())
            })?;
            if !status.success() {
                return Err(format!(
                    "script writer for `{}` exited with {status}",
                    target.display()
                ));
            }
            Ok(target)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    struct FailingWriter;

    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("simulated write failure"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn install_fakes(dir: &TestTempDir) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
        let repo_dir = dir.path.join("repo");
        fs::create_dir_all(&repo_dir)
            .map_err(|err| format!("failed to create `{}`: {err}", repo_dir.display()))?;
        let log_path = dir.path.join("invocations.log");

        let fake_git = dir.write_executable_script(
            "bin/fake-git",
            "\
#!/bin/sh
printf 'git|%s\\n' \"$*\" >> \"$FAKE_LOG\"
if [ \"$1\" = \"rev-parse\" ]; then
  if [ \"$4\" = \"$FAKE_GIT_RESOLVE\" ]; then
    exit 0
  fi
  exit 1
fi
if [ \"$1\" = \"diff\" ]; then
  if [ \"$FAKE_GIT_DIFF_MODE\" = \"fail-stderr\" ]; then
    printf 'bad revision\\n' >&2
    exit 128
  fi
  if [ \"$FAKE_GIT_DIFF_MODE\" = \"fail-silent\" ]; then
    exit 128
  fi
  if [ \"$FAKE_GIT_DIFF_MODE\" = \"empty\" ]; then
    exit 0
  fi
  printf 'diff --git a/crates/symbiote-runtime/src/coordinator.rs b/crates/symbiote-runtime/src/coordinator.rs\\n'
  exit 0
fi
exit 1
",
        )?;

        let fake_cargo = dir.write_executable_script(
            "bin/fake-cargo",
            "\
#!/bin/sh
printf 'cargo|%s|%s|%s\\n' \"$CARGO_TARGET_DIR\" \"$PROPTEST_DISABLE_FAILURE_PERSISTENCE\" \"$*\" >> \"$FAKE_LOG\"
if [ -n \"$FAKE_CARGO_EXIT\" ]; then
  exit \"$FAKE_CARGO_EXIT\"
fi
exit 0
",
        )?;

        Ok((repo_dir, fake_git, fake_cargo, log_path))
    }

    #[test]
    fn resolves_auto_diff_base_candidates_and_fails_when_none_exist() -> Result<(), String> {
        let dir = TestTempDir::new("resolve-base")?;
        let (repo_dir, fake_git, _, log_path) = install_fakes(&dir)?;

        for expected in ["origin/main", "HEAD~1", "HEAD"] {
            let envs = vec![
                (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
                (OsString::from("FAKE_GIT_RESOLVE"), OsString::from(expected)),
            ];
            let resolved = resolve_diff_base(
                &repo_dir,
                fake_git.as_os_str(),
                &DiffBaseSelection::Auto,
                &envs,
            )?;
            assert_eq!(resolved.as_str(), expected);
        }

        let none_envs = vec![
            (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_GIT_RESOLVE"), OsString::from("none")),
        ];
        let none_err = resolve_diff_base(
            &repo_dir,
            fake_git.as_os_str(),
            &DiffBaseSelection::Auto,
            &none_envs,
        );
        assert!(none_err.as_ref().is_err_and(|msg| msg.contains("could not resolve a default")));

        let spawn_err = resolve_diff_base(
            &repo_dir,
            OsStr::new("/nonexistent/symbiote-missing-git"),
            &DiffBaseSelection::Auto,
            &[],
        );
        assert!(spawn_err.as_ref().is_err_and(|msg| msg.contains("failed to spawn")));
        Ok(())
    }

    #[test]
    fn capture_git_diff_reports_stderr_silent_and_spawn_failures() -> Result<(), String> {
        let dir = TestTempDir::new("capture-diff")?;
        let (repo_dir, fake_git, _, log_path) = install_fakes(&dir)?;
        let base = GitBaseRef::try_new(s("HEAD~1")).map_err(|e| e.to_string())?;

        let stderr_envs = vec![
            (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_GIT_DIFF_MODE"), OsString::from("fail-stderr")),
        ];
        let stderr_err = capture_git_diff(&repo_dir, fake_git.as_os_str(), &base, &stderr_envs);
        assert!(stderr_err.as_ref().is_err_and(|msg| msg.contains("bad revision")));

        let silent_envs = vec![
            (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_GIT_DIFF_MODE"), OsString::from("fail-silent")),
        ];
        let silent_err = capture_git_diff(&repo_dir, fake_git.as_os_str(), &base, &silent_envs);
        assert!(silent_err.as_ref().is_err_and(|msg| msg.contains("exited with")));

        let spawn_err = capture_git_diff(
            &repo_dir,
            OsStr::new("/nonexistent/symbiote-missing-git"),
            &base,
            &[],
        );
        assert!(spawn_err.as_ref().is_err_and(|msg| msg.contains("failed to spawn")));
        Ok(())
    }

    #[test]
    fn run_with_programs_executes_isolated_mutants_and_preserves_main_target_dir()
    -> Result<(), String> {
        let dir = TestTempDir::new("run-ok")?;
        let (repo_dir, fake_git, fake_cargo, log_path) = install_fakes(&dir)?;
        let main_cache = repo_dir.join("target/debug/sentinel");
        fs::create_dir_all(main_cache.parent().ok_or("parent")?).map_err(|e| e.to_string())?;
        fs::write(&main_cache, b"untouched").map_err(|e| e.to_string())?;

        let envs = vec![
            (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_GIT_RESOLVE"), OsString::from("origin/main")),
        ];
        let mut stdout = Vec::new();
        run_with_programs(
            &repo_dir,
            &[
                s("--base"),
                s("HEAD~1"),
                s("--file"),
                s("crates/symbiote-runtime/src/coordinator.rs"),
                s("--timeout"),
                s("75"),
                s("--list"),
            ],
            fake_git.as_os_str(),
            fake_cargo.as_os_str(),
            &envs,
            &mut stdout,
        )?;

        let rendered = String::from_utf8(stdout).map_err(|e| e.to_string())?;
        assert!(rendered.contains("mode=list"));
        assert!(rendered.contains("base=HEAD~1"));
        assert!(rendered.contains("timeout=75s"));
        assert!(rendered.contains("target/dst-mutants"));

        let log = fs::read_to_string(&log_path).map_err(|e| e.to_string())?;
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "expected explicit --base to skip rev-parse: {lines:?}");
        assert_eq!(lines[0], "git|diff --no-ext-diff --no-color --unified=3 HEAD~1");
        let isolated = repo_dir.join("target/dst-mutants");
        assert!(
            lines[1].starts_with(&format!("cargo|{}|1|mutants --in-diff ", isolated.display()))
        );
        assert!(lines[1].contains("--test-package symbiote-sim"));
        assert!(lines[1].contains("--test-tool nextest"));
        assert!(lines[1].contains("--cargo-test-arg=--test --cargo-test-arg=sim_scenarios"));
        assert!(lines[1].contains("--cap-lints true --copy-target false"));
        assert!(lines[1].contains("--timeout 75"));
        assert!(lines[1].contains("--file crates/symbiote-runtime/src/coordinator.rs"));
        assert!(lines[1].contains("--list"));

        // Main Cargo cache file is completely untouched and temporary patch file is cleaned up.
        assert_eq!(fs::read(&main_cache).map_err(|e| e.to_string())?, b"untouched");
        let leftover_patches: Vec<_> = fs::read_dir(&isolated)
            .map_err(|e| e.to_string())?
            .flatten()
            .filter(|entry| entry.path().extension().and_then(OsStr::to_str) == Some("patch"))
            .collect();
        assert!(leftover_patches.is_empty(), "temp diff file must be removed on exit");
        Ok(())
    }

    #[test]
    fn empty_diff_returns_ok_without_invoking_cargo_mutants() -> Result<(), String> {
        let dir = TestTempDir::new("empty-diff")?;
        let (repo_dir, fake_git, fake_cargo, log_path) = install_fakes(&dir)?;
        let envs = vec![
            (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_GIT_RESOLVE"), OsString::from("HEAD~1")),
            (OsString::from("FAKE_GIT_DIFF_MODE"), OsString::from("empty")),
        ];
        let mut stdout = Vec::new();
        run_with_programs(
            &repo_dir,
            &[],
            fake_git.as_os_str(),
            fake_cargo.as_os_str(),
            &envs,
            &mut stdout,
        )?;
        let rendered = String::from_utf8(stdout).map_err(|e| e.to_string())?;
        assert!(rendered.contains("empty diff against `HEAD~1`"));

        let log = fs::read_to_string(&log_path).map_err(|e| e.to_string())?;
        assert!(!log.contains("cargo|"), "empty diff must not spawn cargo mutants: {log}");
        assert!(!repo_dir.join("target/dst-mutants").exists());

        let write_err = run_with_programs(
            &repo_dir,
            &[],
            fake_git.as_os_str(),
            fake_cargo.as_os_str(),
            &envs,
            &mut FailingWriter,
        );
        assert!(write_err.as_ref().is_err_and(|msg| msg.contains("failed to write dst-mutants")));
        Ok(())
    }

    #[test]
    fn maps_cargo_mutants_exit_codes_spawn_errors_and_header_write_failures() -> Result<(), String>
    {
        let dir = TestTempDir::new("exit-codes")?;
        let (repo_dir, fake_git, fake_cargo, log_path) = install_fakes(&dir)?;

        let cases = [
            ("2", "found surviving mutants"),
            ("3", "hit per-mutant timeout"),
            ("1", "exited with"),
        ];
        for (exit_code, expected) in cases {
            let envs = vec![
                (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
                (OsString::from("FAKE_CARGO_EXIT"), OsString::from(exit_code)),
            ];
            let mut stdout = Vec::new();
            let err = run_with_programs(
                &repo_dir,
                &[s("--base=HEAD~1")],
                fake_git.as_os_str(),
                fake_cargo.as_os_str(),
                &envs,
                &mut stdout,
            );
            assert!(
                err.as_ref().is_err_and(|msg| msg.contains(expected)),
                "expected `{expected}` for cargo exit {exit_code}, got: {err:?}"
            );
        }

        let envs = vec![(OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string())];
        let mut stdout = Vec::new();
        let spawn_err = run_with_programs(
            &repo_dir,
            &[s("--base=HEAD~1")],
            fake_git.as_os_str(),
            OsStr::new("/nonexistent/symbiote-missing-cargo"),
            &envs,
            &mut stdout,
        );
        assert!(spawn_err.as_ref().is_err_and(|msg| msg.contains("failed to spawn")));

        let header_err = run_with_programs(
            &repo_dir,
            &[s("--base=HEAD~1")],
            fake_git.as_os_str(),
            fake_cargo.as_os_str(),
            &envs,
            &mut FailingWriter,
        );
        assert!(header_err.as_ref().is_err_and(|msg| msg.contains("failed to write dst-mutants")));

        // Propagate resolve_diff_base, capture_git_diff, and write_temp_diff_file errors.
        let no_base_envs = vec![
            (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_GIT_RESOLVE"), OsString::from("none")),
        ];
        let mut out = Vec::new();
        let resolve_err = run_with_programs(
            &repo_dir,
            &[],
            fake_git.as_os_str(),
            fake_cargo.as_os_str(),
            &no_base_envs,
            &mut out,
        );
        assert!(resolve_err.as_ref().is_err_and(|msg| msg.contains("could not resolve a default")));

        let diff_fail_envs = vec![
            (OsString::from("FAKE_LOG"), log_path.as_os_str().to_os_string()),
            (OsString::from("FAKE_GIT_DIFF_MODE"), OsString::from("fail-stderr")),
        ];
        let diff_err = run_with_programs(
            &repo_dir,
            &[s("--base=HEAD~1")],
            fake_git.as_os_str(),
            fake_cargo.as_os_str(),
            &diff_fail_envs,
            &mut out,
        );
        assert!(diff_err.as_ref().is_err_and(|msg| msg.contains("bad revision")));

        let blocker_repo = dir.path.join("blocker-repo");
        fs::create_dir_all(blocker_repo.join("target")).map_err(|e| e.to_string())?;
        fs::write(blocker_repo.join("target/dst-mutants"), b"file").map_err(|e| e.to_string())?;
        let temp_err = run_with_programs(
            &blocker_repo,
            &[s("--base=HEAD~1")],
            fake_git.as_os_str(),
            fake_cargo.as_os_str(),
            &envs,
            &mut out,
        );
        assert!(temp_err.as_ref().is_err_and(|msg| msg.contains("failed to create isolated")));
        Ok(())
    }

    #[test]
    fn dst_mutants_subprocesses_receive_null_stdin() -> Result<(), String> {
        let dir = TestTempDir::new("null-stdin")?;
        let repo_dir = dir.path.join("repo");
        fs::create_dir_all(&repo_dir).map_err(|err| err.to_string())?;
        let check_stdin_git = dir.write_executable_script(
            "bin/check-stdin-git",
            "#!/bin/sh\nif read -r line; then exit 1; fi\nif [ \"$1\" = \"rev-parse\" ]; then exit 0; fi\nprintf 'diff --git a/a.rs b/a.rs\\n'\n",
        )?;
        let check_stdin_cargo = dir.write_executable_script(
            "bin/check-stdin-cargo",
            "#!/bin/sh\nif read -r line; then exit 1; fi\nexit 0\n",
        )?;
        let mut out = Vec::new();
        run_with_programs(
            &repo_dir,
            &[],
            check_stdin_git.as_os_str(),
            check_stdin_cargo.as_os_str(),
            &[],
            &mut out,
        )?;
        Ok(())
    }
}
