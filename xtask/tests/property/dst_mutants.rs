use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicU64;

use proptest::prelude::*;

use super::{
    DST_TEST_PACKAGE, DST_TEST_TARGET, DiffBaseSelection, ISOLATED_TARGET_SUBDIR,
    build_mutants_command_spec, capture_git_diff, format_command_spec, parse_args,
    resolve_diff_base, run, run_mutants_command_spec, run_with_programs, write_diff_bytes,
    write_temp_diff_file_with,
};
use crate::domain::{
    DstMutantsMode, GitBaseRef, MAX_MUTANT_TIMEOUT_SECS, MIN_MUTANT_TIMEOUT_SECS, MutantTimeoutSecs,
};

struct FailWriter;

impl io::Write for FailWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("write boom"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn failing_diff_writer(_w: &mut dyn io::Write, _b: &[u8], _p: &Path) -> Result<(), String> {
    Err("injected temp diff write error".to_owned())
}

#[cfg(unix)]
fn write_executable_script(path: &Path, body: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, body).map_err(|e| e.to_string())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn parse_args_and_command_spec_cover_every_option_and_reject_duplicates_or_invalid_values(
        timeout_secs in MIN_MUTANT_TIMEOUT_SECS..=MAX_MUTANT_TIMEOUT_SECS,
        use_equals in any::<bool>(),
        list_mode in any::<bool>(),
        base_suffix in "[a-z0-9]{2,8}",
        file_slug in "[a-z0-9_]{2,8}",
    ) {
        // Default config
        let def = parse_args(&[]);
        prop_assert!(def.is_ok());
        if let Ok(cfg) = def {
            prop_assert_eq!(cfg.base, DiffBaseSelection::Auto);
            prop_assert!(cfg.files.is_empty());
            prop_assert_eq!(cfg.timeout, MutantTimeoutSecs::default_timeout());
            prop_assert_eq!(cfg.mode, DstMutantsMode::Run);
        }

        // Valid combinations
        let base_str = format!("rev-{base_suffix}");
        let file_str = format!("crates/symbiote-kernel/src/{file_slug}.rs");
        let mut args = Vec::new();
        if use_equals {
            args.push(format!("--base={base_str}"));
            args.push(format!("--file={file_str}"));
            args.push(format!("--timeout={timeout_secs}"));
        } else {
            args.extend([
                "--base".to_owned(),
                base_str.clone(),
                "--file".to_owned(),
                file_str.clone(),
                "--timeout".to_owned(),
                timeout_secs.to_string(),
            ]);
        }
        if list_mode {
            args.push("--list".to_owned());
        }

        let parsed = parse_args(&args);
        prop_assert!(parsed.is_ok());
        if let Ok(cfg) = parsed {
            prop_assert_eq!(cfg.timeout.as_u16(), timeout_secs);
            prop_assert_eq!(cfg.mode.is_list_only(), list_mode);
            prop_assert_eq!(cfg.files.len(), 1);

            let iso = Path::new("/tmp/repo/target").join(ISOLATED_TARGET_SUBDIR);
            let diff = iso.join("in-diff.patch");
            let spec = build_mutants_command_spec(
                OsStr::new("cargo"),
                &iso,
                &diff,
                &cfg,
                &[(OsString::from("K"), OsString::from("V"))],
            );
            let rendered = format_command_spec(&spec);
            prop_assert!(rendered.contains(DST_TEST_PACKAGE));
            prop_assert!(rendered.contains(DST_TEST_TARGET));
            prop_assert!(rendered.contains(&file_str));
            prop_assert_eq!(rendered.contains("--list"), list_mode);
        }

        // Every parse error branch
        let invalid: &[&[&str]] = &[
            &["--base=-dash"],
            &["--base", "-dash"],
            &["--base"],
            &["--base=a", "--base=b"],
            &["--base=a", "--base", "b"],
            &["--file=-dash"],
            &["--file", "-dash"],
            &["--file"],
            &["--timeout=abc"],
            &["--timeout", "abc"],
            &["--timeout=4"],
            &["--timeout=601"],
            &["--timeout"],
            &["--timeout=10", "--timeout=20"],
            &["--timeout=10", "--timeout", "20"],
            &["--unknown"],
        ];
        for case in invalid {
            let owned: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
            prop_assert!(parse_args(&owned).is_err());
        }
    }

    #[test]
    fn diff_capture_temp_file_allocation_and_exit_code_mapping_preserve_contracts(
        tag in "[a-z0-9]{3,8}",
    ) {
        let tmp = std::env::temp_dir().join(format!(
            "xtask-dstm-prop-{}-{tag}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&tmp));
        prop_assert!(fs::create_dir_all(&tmp).is_ok());

        // Top-level run() fails fast on invalid args
        prop_assert!(run(&tmp, &["--bad".to_owned()]).is_err());

        // write_diff_bytes error path
        prop_assert!(write_diff_bytes(&mut FailWriter, b"diff", Path::new("p")).is_err());

        // write_temp_diff_file_with: create_dir_all err (file blocking dir), AlreadyExists retry + exhaustion, write_fn err, open non-AlreadyExists err
        let blocking_file = tmp.join("not_a_dir");
        prop_assert!(fs::write(&blocking_file, b"x").is_ok());
        prop_assert!(
            write_temp_diff_file_with(&blocking_file, b"d", &AtomicU64::new(0), 2, write_diff_bytes)
                .is_err()
        );

        let iso = tmp.join("iso");
        prop_assert!(fs::create_dir_all(&iso).is_ok());
        let pid = std::process::id();
        // Pre-occupy seq 0 and seq 1 -> max_attempts=2 exhausts after AlreadyExists retries!
        let p0 = iso.join(format!("in-diff-{pid}-0.patch"));
        let p1 = iso.join(format!("in-diff-{pid}-1.patch"));
        prop_assert!(fs::write(&p0, b"").is_ok());
        prop_assert!(fs::write(&p1, b"").is_ok());
        prop_assert!(
            write_temp_diff_file_with(&iso, b"d", &AtomicU64::new(0), 2, write_diff_bytes).is_err()
        );
        // write_fn error cleans up temp file on drop
        prop_assert!(
            write_temp_diff_file_with(&iso, b"d", &AtomicU64::new(10), 2, failing_diff_writer)
                .is_err()
        );
        // Read-only iso dir -> OpenOptions non-AlreadyExists PermissionDenied error!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let ro_dir = tmp.join("ro_iso");
            prop_assert!(fs::create_dir_all(&ro_dir).is_ok());
            drop(fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)));
            let ro_res =
                write_temp_diff_file_with(&ro_dir, b"d", &AtomicU64::new(0), 2, write_diff_bytes);
            drop(fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)));
            prop_assert!(ro_res.is_err());
        }

        // Git repo setup for resolve_diff_base, capture_git_diff, and run_with_programs
        let repo = tmp.join("repo");
        prop_assert!(fs::create_dir_all(&repo).is_ok());
        let git_ok = |args: &[&str]| {
            Command::new("git").arg("-C").arg(&repo).args(args).status().is_ok_and(|s| s.success())
        };
        prop_assert!(git_ok(&["init", "-q"]));
        prop_assert!(git_ok(&["config", "user.email", "t@example.com"]));
        prop_assert!(git_ok(&["config", "user.name", "T"]));
        // Empty repo with no commits -> Auto resolve_diff_base fails all candidates (both directly and inside run_with_programs)!
        prop_assert!(
            resolve_diff_base(
                &repo,
                OsStr::new("git"),
                &DiffBaseSelection::Auto,
                &[(OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0"))],
            )
            .is_err()
        );
        let mut out_err = Vec::new();
        prop_assert!(
            run_with_programs(&repo, &[], OsStr::new("git"), OsStr::new("true"), &[], &mut out_err)
                .is_err()
        );
        prop_assert!(
            run_with_programs(
                &repo,
                &["--base=HEAD".to_owned()],
                OsStr::new("git"),
                OsStr::new("true"),
                &[],
                &mut out_err,
            )
            .is_err()
        );
        // Missing git binary -> spawn error on resolve_diff_base and capture_git_diff
        let bad_git = OsStr::new("/nonexistent/symbiote-missing-git");
        prop_assert!(resolve_diff_base(&repo, bad_git, &DiffBaseSelection::Auto, &[]).is_err());
        if let Ok(head_ref) = GitBaseRef::try_new("HEAD".to_owned()) {
            prop_assert!(capture_git_diff(&repo, bad_git, &head_ref, &[]).is_err());
            // Invalid rev -> non-empty stderr on git diff failure
            prop_assert!(
                capture_git_diff(
                    &repo,
                    OsStr::new("git"),
                    &head_ref,
                    &[(OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0"))],
                )
                .is_err()
            );
        }

        // Add one commit -> HEAD resolves cleanly, empty diff returns Ok
        prop_assert!(fs::write(repo.join("f.txt"), "v1\n").is_ok());
        prop_assert!(git_ok(&["add", "f.txt"]));
        prop_assert!(git_ok(&["commit", "-q", "-m", "init"]));
        let auto_ref = resolve_diff_base(&repo, OsStr::new("git"), &DiffBaseSelection::Auto, &[]);
        prop_assert!(auto_ref.is_ok());
        let mut out = Vec::new();
        prop_assert!(
            run_with_programs(&repo, &[], OsStr::new("git"), OsStr::new("true"), &[], &mut out)
                .is_ok()
        );
        // Empty diff with FailWriter hits summary write error
        prop_assert!(
            run_with_programs(
                &repo,
                &[],
                OsStr::new("git"),
                OsStr::new("true"),
                &[],
                &mut FailWriter,
            )
            .is_err()
        );

        // Modify file -> non-empty diff! First block repo/target with a file so write_temp_diff_file fails inside run_with_programs
        prop_assert!(fs::write(repo.join("f.txt"), "v2\n").is_ok());
        prop_assert!(fs::write(repo.join("target"), b"block").is_ok());
        prop_assert!(
            run_with_programs(
                &repo,
                &["--base=HEAD".to_owned()],
                OsStr::new("git"),
                OsStr::new("true"),
                &[],
                &mut out,
            )
            .is_err()
        );
        drop(fs::remove_file(repo.join("target")));
        // Exercise header write error, Ok exit 0, exit 2 (surviving), exit 3 (timeout), exit 1 (other), spawn err, and silent stderr git failure
        prop_assert!(fs::write(repo.join("f.txt"), "v2\n").is_ok());
        prop_assert!(
            run_with_programs(
                &repo,
                &["--base=HEAD".to_owned()],
                OsStr::new("git"),
                OsStr::new("true"),
                &[],
                &mut FailWriter,
            )
            .is_err()
        );
        prop_assert!(
            run_with_programs(
                &repo,
                &["--base=HEAD".to_owned()],
                OsStr::new("git"),
                OsStr::new("true"),
                &[],
                &mut out,
            )
            .is_ok()
        );
        // Missing cargo binary -> spawn error in run_mutants_command_spec
        prop_assert!(
            run_with_programs(
                &repo,
                &["--base=HEAD".to_owned()],
                OsStr::new("git"),
                OsStr::new("/nonexistent/symbiote-missing-cargo"),
                &[],
                &mut out,
            )
            .is_err()
        );

        #[cfg(unix)]
        {
            // Exit 2 (surviving mutants), exit 3 (timeout), exit 1 (other), and silent-stderr git exit 1
            for (code, needle) in [(2, "surviving mutants"), (3, "per-mutant timeout"), (1, "exited with")] {
                let script = tmp.join(format!("exit_{code}.sh"));
                let body = format!("#!/bin/sh\nexit {code}\n");
                prop_assert!(write_executable_script(&script, &body).is_ok());
                let res = run_with_programs(
                    &repo,
                    &["--base=HEAD".to_owned()],
                    OsStr::new("git"),
                    script.as_os_str(),
                    &[],
                    &mut out,
                );
                prop_assert!(res.is_err());
                if let Err(msg) = res {
                    prop_assert!(msg.contains(needle));
                }
            }
            // Silent stderr git diff failure (empty detail branch in capture_git_diff)
            let silent_fail = tmp.join("exit_1.sh");
            if let Ok(head_ref) = GitBaseRef::try_new("HEAD".to_owned()) {
                let silent_res = capture_git_diff(&repo, silent_fail.as_os_str(), &head_ref, &[]);
                prop_assert!(silent_res.is_err());
            }
            // Exercise run_mutants_command_spec directly with extra envs
            if let Ok(cfg) = parse_args(&["--list".to_owned()]) {
                let spec = build_mutants_command_spec(
                    OsStr::new("true"),
                    &iso,
                    &iso.join("d.patch"),
                    &cfg,
                    &[(OsString::from("FOO"), OsString::from("BAR"))],
                );
                prop_assert!(run_mutants_command_spec(&repo, &spec, &iso).is_ok());
            }
        }

        drop(fs::remove_dir_all(&tmp));
    }
}
