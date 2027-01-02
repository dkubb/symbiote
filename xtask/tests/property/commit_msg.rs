use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

use proptest::prelude::*;

use super::{
    CommitRecord, DEFAULT_COMMIT_MSG_BASELINE, ResolvedCandidateRange, ensure_not_shallow_with,
    is_canonical_merge_subject, load_plan_task_ids, parse_candidate_commits_stdout,
    parse_commit_msg_args, parse_commit_range, parse_is_shallow_output,
    parse_non_merge_commits_stdout, parse_resolved_commit_sha, parse_resolved_rev_args,
    peel_commit_sha_with, read_candidate_commits_with, read_commit_timestamp_with,
    resolve_candidate_range_with, run, run_and_print_with, run_with_baseline,
    run_with_baseline_and_git, short_commit_sha, validate_candidate_commit_message,
    validate_candidate_commits_with, validate_commit_message,
};
use crate::domain::{AtomicCommitVerb, TaskId};

fn run_git_env(repo: &Path, envs: &[(&str, &str)], args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args);
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|err| format!("git spawn failed: {err}"))?;
    if !out.status.success() {
        return Err(format!("git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    run_git_env(repo, &[], args)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn commit_message_and_range_validation_enforces_verbs_trailers_and_continuation(
        verb_idx in 0usize..9,
        task_num in 1u32..500,
        short_id in "[0-9a-f]{4,12}",
        summary in "[a-z][a-z0-9 ]{2,20}",
    ) {
        let verb = AtomicCommitVerb::members()[verb_idx];
        let task_str = format!("T-TASK-{task_num}");
        let mut valid_ids = BTreeSet::new();
        if let Ok(tid) = TaskId::try_new(task_str.clone()) {
            let _ = valid_ids.insert(tid);
        }

        // short_commit_sha truncation boundary
        prop_assert_eq!(short_commit_sha(&short_id).len(), short_id.len().min(8));

        // parse_commit_range / parse_commit_msg_args: empty, explicit, --candidate, blank, leading-dash, extra args
        prop_assert!(parse_commit_range(&[]).is_ok());
        prop_assert!(parse_commit_range(&["HEAD~1..HEAD".to_owned()]).is_ok());
        prop_assert!(parse_commit_msg_args(&["--candidate".to_owned(), "HEAD~1..HEAD".to_owned()]).is_ok());
        prop_assert!(parse_commit_range(&["   ".to_owned()]).is_err());
        prop_assert!(parse_commit_range(&["--bad".to_owned()]).is_err());
        prop_assert!(parse_commit_range(&[" -bad".to_owned()]).is_err());
        prop_assert!(parse_commit_range(&["a".to_owned(), "b".to_owned()]).is_err());
        prop_assert!(parse_commit_msg_args(&["--candidate".to_owned()]).is_err());
        prop_assert!(parse_commit_msg_args(&["--candidate".to_owned(), "   ".to_owned()]).is_err());
        prop_assert!(parse_commit_msg_args(&["--candidate".to_owned(), "-bad".to_owned()]).is_err());
        prop_assert!(parse_commit_msg_args(&["--candidate".to_owned(), "a".to_owned(), "b".to_owned()]).is_err());

        // Valid commit with CRLF, continuation lines (both after non-empty & empty value), Generated-by, unknown trailer, trailing blanks
        let valid_msg = format!(
            "{} {}\r\n\r\nBody line.\r\n\r\nGenerated-by: agent\r\n  folded-detail\r\nNotes:\r\n\tcontinued-after-empty\r\nTask: {task_str}\r\n\r\n",
            verb.as_str(),
            summary.trim(),
        );
        prop_assert!(validate_commit_message(&short_id, &valid_msg, &valid_ids).is_ok());

        // Every rejection path in validate_commit_message
        let bad_messages = [
            String::new(),
            "   \n\nBody\n\nTask: T-TASK-1".to_owned(),
            "[WIP] Add draft\n\nTask: T-TASK-1".to_owned(),
            "fixup! Add draft\n\nTask: T-TASK-1".to_owned(),
            "squash! Add draft\n\nTask: T-TASK-1".to_owned(),
            "amend! Add draft\n\nTask: T-TASK-1".to_owned(),
            "fixup!Add draft\n\nTask: T-TASK-1".to_owned(),
            "\u{00a0}Add draft\n\nTask: T-TASK-1".to_owned(),
            "\x0bAdd draft\n\nTask: T-TASK-1".to_owned(),
            "Add draft\n\nTask: \x0bT-TASK-1".to_owned(),
            "Add draft\n\u{00a0}\nTask: T-TASK-1".to_owned(),
            "Fix\n\nTask: T-TASK-1".to_owned(),
            "SingleWord\n\nTask: T-TASK-1".to_owned(),
            "BadVerb summary\n\nTask: T-TASK-1".to_owned(),
            format!("{} summary without blank line", verb.as_str()),
            format!("{} summary\n\nNot a trailer paragraph", verb.as_str()),
            format!("{} summary\n\n  orphan continuation", verb.as_str()),
            format!("{} summary\n\nTask: ", verb.as_str()),
            format!("{} summary\n\nTask: T-UNKNOWN-999", verb.as_str()),
            format!("{} summary\n\ntask: {task_str}", verb.as_str()),
            format!("{} summary\n\nGenerated-by: \nTask: {task_str}", verb.as_str()),
            format!("{} summary\n\nSigned-off-by: Alice", verb.as_str()),
        ];
        for bad in &bad_messages {
            prop_assert!(validate_commit_message(&short_id, bad, &valid_ids).is_err());
        }

        // parse_non_merge_commits_stdout: empty, valid, malformed record, non-hex sha, invalid UTF-8
        prop_assert_eq!(parse_non_merge_commits_stdout(Vec::new(), "r"), Ok(Vec::new()));
        let rec = format!("\0{short_id}\x1fAdd ok\n\nTask: {task_str}\0");
        let parsed = parse_non_merge_commits_stdout(rec.into_bytes(), "r");
        prop_assert!(parsed.is_ok());
        prop_assert!(parse_non_merge_commits_stdout(b"no-separator\0".to_vec(), "r").is_err());
        prop_assert!(parse_non_merge_commits_stdout(b"not-hex\x1fAdd ok\0".to_vec(), "r").is_err());
        prop_assert!(parse_non_merge_commits_stdout(vec![0xff, 0xfe], "r").is_err());

        // Shallow-output, rev-parse, and resolved SHA boundaries
        prop_assert_eq!(parse_is_shallow_output("true\n"), Ok(true));
        prop_assert_eq!(parse_is_shallow_output("false\n"), Ok(false));
        prop_assert!(parse_is_shallow_output("maybe").is_err());
        prop_assert_eq!(parse_resolved_commit_sha("deadbeef\n", "HEAD"), Ok("deadbeef".to_owned()));
        prop_assert!(parse_resolved_commit_sha("not-hex", "HEAD").is_err());
        prop_assert_eq!(
            parse_resolved_rev_args("\n11111111\n^00000000\n", "a..b"),
            Ok(ResolvedCandidateRange {
                rev_args: vec!["11111111".to_owned(), "^00000000".to_owned()],
                excluded_base: Some("00000000".to_owned()),
            })
        );
        prop_assert_eq!(
            parse_resolved_rev_args("11111111\n^00000000\n^22222222\n", "m^!"),
            Ok(ResolvedCandidateRange {
                rev_args: vec!["11111111".to_owned(), "^00000000".to_owned(), "^22222222".to_owned()],
                excluded_base: None,
            })
        );
        prop_assert!(parse_resolved_rev_args(" \n", "e").is_err());
        prop_assert!(parse_resolved_rev_args("not-hex\n", "b").is_err());
        prop_assert!(parse_resolved_rev_args("^not-hex\n", "b").is_err());

        // Candidate mode: merge subjects, candidate messages, stdout parsing, and timestamps
        prop_assert!(is_canonical_merge_subject("Merge feat onto main"));
        prop_assert!(is_canonical_merge_subject("Merge origin/main into feat"));
        prop_assert!(!is_canonical_merge_subject("Add feat"));
        prop_assert!(!is_canonical_merge_subject("Merge"));
        prop_assert!(!is_canonical_merge_subject("Merge  onto main"));
        prop_assert!(!is_canonical_merge_subject("Merge \t onto main"));
        prop_assert!(!is_canonical_merge_subject("Merge feat from main"));
        prop_assert!(!is_canonical_merge_subject("Merge feat onto "));
        prop_assert!(!is_canonical_merge_subject("Merge feat onto \tmain"));
        prop_assert!(!is_canonical_merge_subject("Merge feat onto main."));
        prop_assert!(!is_canonical_merge_subject("Merge feat onto main extra"));

        let clean_summary = summary.trim().replace("and", "x").replace("or", "y");
        let valid_cand = format!(
            "{} {clean_summary}\r\n\r\nBody text.\r\n- Add item.\r\n* Fix bug.\r\n\r\nReviewed-by: {}\r\n - folded\r\nTask: {task_str}\r\n\r\n",
            verb.as_str(),
            "r".repeat(80),
        );
        prop_assert!(validate_candidate_commit_message(&short_id, false, &valid_cand, &valid_ids).is_ok());
        let valid_merge = format!("Merge feat onto main\n\nTask: {task_str}\n");
        prop_assert!(
            validate_candidate_commit_message(&short_id, true, &valid_merge, &valid_ids).is_ok()
        );

        let long_subj = format!("Add {}", "a".repeat(69));
        let long_body = "b".repeat(73);
        for (is_merge, msg) in [
            (false, String::new()),
            (false, format!("\n\nTask: {task_str}\n")),
            (false, format!(" Add x\n\nTask: {task_str}\n")),
            (false, format!("Add x \n\nTask: {task_str}\n")),
            (false, format!("Add x\n\nTask: {task_str} \n")),
            (false, format!("Add x\r\r\n\r\nTask: {task_str}\r\n")),
            (false, format!("Add x\n\nTask: {task_str}\x1e\n")),
            (false, format!("Add x.\n\nTask: {task_str}\n")),
            (false, format!("Add x and y\n\nTask: {task_str}\n")),
            (false, format!("Add x (or) y\n\nTask: {task_str}\n")),
            (false, format!("Add x and/or y\n\nTask: {task_str}\n")),
            (false, format!("Add x\u{2014}and y\n\nTask: {task_str}\n")),
            (false, format!("Add x\nTask: {task_str}\n")),
            (false, "Add x\n".to_owned()),
            (false, format!("Update x\n\nTask: {task_str}\n")),
            (false, format!("{long_subj}\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\n{long_body}\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\nWhat: detail\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\nWhy: detail\nTask: {task_str}\n")),
            (false, format!("Add x\n\nHow: detail\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\n-\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\n-Add missing space.\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\n- Add.\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\n- Update bad.\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\n- Add no period\n\nTask: {task_str}\n")),
            (false, format!("Add x\n\n- Add .\n\nTask: {task_str}\n")),
            (true, format!("Merge branch 'feat'\n\nTask: {task_str}\n")),
            (true, "Merge feat onto main\n".to_owned()),
        ] {
            prop_assert!(validate_candidate_commit_message(&short_id, is_merge, &msg, &valid_ids).is_err());
        }

        let cand_rec = format!("\0{short_id}\x1f0000\x1f1000\x1fAdd ok\n\nTask: {task_str}\0");
        prop_assert_eq!(parse_candidate_commits_stdout(Vec::new(), "r"), Ok(Vec::new()));
        prop_assert!(parse_candidate_commits_stdout(cand_rec.into_bytes(), "r").is_ok());
        for bad_raw in [
            vec![0xff, 0xfe],
            b"\x1fp\x1f1\x1fm\0".to_vec(),
            b"not-hex\x1fp\x1f1\x1fm\0".to_vec(),
            b"abc\0".to_vec(),
            b"abc\x1fp\0".to_vec(),
            b"abc\x1fp\x1f1\0".to_vec(),
            b"abc\x1fp\x1fnotint\x1fm\0".to_vec(),
        ] {
            prop_assert!(parse_candidate_commits_stdout(bad_raw, "r").is_err());
        }

        let c1 = CommitRecord {
            sha: "11111111".to_owned(),
            parents: vec!["00000000".to_owned()],
            committer_timestamp: 1000,
            message: format!("Add one\n\nTask: {task_str}\n"),
        };
        let c2_ok = CommitRecord {
            sha: "22222222".to_owned(),
            parents: vec!["11111111".to_owned()],
            committer_timestamp: 1001,
            message: format!("Add two\n\nTask: {task_str}\n"),
        };
        let c2_bad = CommitRecord {
            sha: "22222222".to_owned(),
            parents: vec!["11111111".to_owned()],
            committer_timestamp: 1000,
            message: format!("Add two\n\nTask: {task_str}\n"),
        };
        let mut ok_zero = |_: &str| Ok(0);
        let mut ok_999 = |_: &str| Ok(999);
        let mut err_fn = |_: &str| Err("err".to_owned());
        prop_assert!(
            validate_candidate_commits_with(&[c1.clone(), c2_ok.clone()], Some("00000000"), &valid_ids, &mut ok_zero).is_ok()
        );
        prop_assert!(
            validate_candidate_commits_with(&[c1.clone(), c2_ok], Some("99999999"), &valid_ids, &mut ok_999).is_ok()
        );
        prop_assert!(
            validate_candidate_commits_with(std::slice::from_ref(&c1), Some("99999999"), &valid_ids, &mut err_fn).is_err()
        );
        prop_assert!(
            validate_candidate_commits_with(&[c1, c2_bad], Some("00000000"), &valid_ids, &mut ok_zero).is_err()
        );
    }

    #[test]
    fn manifest_loading_and_git_range_execution_enforce_plan_and_archive_invariants(
        tag in "[a-z0-9]{3,8}",
    ) {
        let tmp = std::env::temp_dir().join(format!(
            "xtask-cmsg-prop-{}-{tag}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&tmp));
        prop_assert!(fs::create_dir_all(tmp.join("docs")).is_ok());

        // Missing plan.yaml -> Err both directly and via run_with_baseline_and_git
        prop_assert!(load_plan_task_ids(&tmp).is_err());
        prop_assert!(run_with_baseline_and_git(&tmp, &[], DEFAULT_COMMIT_MSG_BASELINE, OsStr::new("git")).is_err());

        // Invalid YAML, non-hash root, missing tasks seq, non-hash entry, missing id, invalid id
        let bad_plans = [
            ":\n  - [unclosed",
            "- just a list\n",
            "version: 1\n",
            "tasks:\n  - not_a_map\n",
            "tasks:\n  - title: Missing id\n",
            "tasks:\n  - id: \"\"\n",
        ];
        for bad in bad_plans {
            prop_assert!(fs::write(tmp.join("plan.yaml"), bad).is_ok());
            prop_assert!(load_plan_task_ids(&tmp).is_err());
        }

        // Unreadable plan.yaml (directory) -> read_to_string Err? Note is_file() is false for dir; use symlink or chmod 0o000!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let p = tmp.join("plan.yaml");
            prop_assert!(fs::write(&p, "tasks: []\n").is_ok());
            drop(fs::set_permissions(&p, fs::Permissions::from_mode(0o000)));
            let r = load_plan_task_ids(&tmp);
            drop(fs::set_permissions(&p, fs::Permissions::from_mode(0o600)));
            prop_assert!(r.is_err());
        }

        // Valid plan.yaml without archive -> Ok(1) (covers archive_path.is_file() == false branch)
        prop_assert!(fs::write(tmp.join("plan.yaml"), "tasks:\n  - id: T-ONE\n").is_ok());
        let loaded_no_arch = load_plan_task_ids(&tmp);
        prop_assert!(loaded_no_arch.is_ok());
        if let Ok(ids) = loaded_no_arch {
            prop_assert_eq!(ids.len(), 1);
        }
        // Valid plan.yaml + archive (both error & valid archive)
        prop_assert!(fs::write(tmp.join("docs/plan-archive.yaml"), "bad: true\n").is_ok());
        prop_assert!(load_plan_task_ids(&tmp).is_err());
        prop_assert!(fs::write(tmp.join("docs/plan-archive.yaml"), "tasks:\n  - id: T-ARCH\n").is_ok());
        let loaded = load_plan_task_ids(&tmp);
        prop_assert!(loaded.is_ok());
        if let Ok(ids) = loaded {
            prop_assert_eq!(ids.len(), 2);
        }

        // Non-git directory check before `git init`
        prop_assert!(ensure_not_shallow_with(&tmp, OsStr::new("git")).is_err());

        // Real tiny git repo exercising baseline ancestor check, explicit range, print helper, and errors
        prop_assert!(run_git(&tmp, &["init", "-q"]).is_ok());
        prop_assert!(run_git(&tmp, &["config", "user.email", "test@example.com"]).is_ok());
        prop_assert!(run_git(&tmp, &["config", "user.name", "Test"]).is_ok());
        prop_assert!(fs::write(tmp.join("a.txt"), "1\n").is_ok());
        prop_assert!(run_git(&tmp, &["add", "."]).is_ok());
        prop_assert!(run_git_env(
            &tmp,
            &[("GIT_AUTHOR_DATE", "1700000010 +0000"), ("GIT_COMMITTER_DATE", "1700000010 +0000")],
            &["commit", "-q", "-m", "Add base\n\nTask: T-ONE"],
        ).is_ok());
        let base_sha = run_git(&tmp, &["rev-parse", "HEAD"]);
        prop_assert!(base_sha.is_ok());
        prop_assert!(fs::write(tmp.join("b.txt"), "2\n").is_ok());
        prop_assert!(run_git(&tmp, &["add", "b.txt"]).is_ok());
        prop_assert!(run_git_env(
            &tmp,
            &[("GIT_AUTHOR_DATE", "1700000020 +0000"), ("GIT_COMMITTER_DATE", "1700000020 +0000")],
            &["commit", "-q", "-m", "Add archived task commit\n\nTask: T-ARCH"],
        ).is_ok());

        if let Ok(base) = base_sha {
            // Default range via baseline -> Ok(1)
            prop_assert_eq!(run_with_baseline(&tmp, &[], &base), Ok(1));
            prop_assert!(run_and_print_with(&tmp, &[], &base, OsStr::new("git")).is_ok());
            // Explicit range -> Ok
            let exp_range = vec![format!("{base}..HEAD")];
            prop_assert!(run_and_print_with(&tmp, &exp_range, &base, OsStr::new("git")).is_ok());
            // Candidate mode -> Ok (range & single-ref external parent lookup), empty range Err, bad base Err, bad rev Err
            let cand_args = vec!["--candidate".to_owned(), format!("{base}..HEAD")];
            prop_assert_eq!(run_with_baseline(&tmp, &cand_args, &base), Ok(1));
            prop_assert_eq!(run_with_baseline(&tmp, &["--candidate".to_owned(), "HEAD".to_owned()], &base), Ok(2));
            prop_assert!(run_and_print_with(&tmp, &cand_args, &base, OsStr::new("git")).is_ok());
            prop_assert!(run_with_baseline(&tmp, &["--candidate".to_owned(), "HEAD..HEAD".to_owned()], &base).is_err());
            prop_assert!(run_with_baseline(&tmp, &["--candidate".to_owned(), "nonexistent_ref..HEAD".to_owned()], &base).is_err());
            prop_assert!(run_with_baseline(&tmp, &["--candidate".to_owned(), "nonexistent_ref".to_owned()], &base).is_err());
            // Direct helper checks for rev-parse, peel, log, & parent timestamp lookup
            let blob_oid = run_git(&tmp, &["rev-parse", "HEAD:plan.yaml"]);
            prop_assert!(blob_oid.is_ok());
            if let Ok(blob) = blob_oid {
                let bad_blob = format!("^{blob}");
                prop_assert!(resolve_candidate_range_with(&tmp, &bad_blob, OsStr::new("git")).is_err());
            }
            prop_assert_eq!(read_commit_timestamp_with(&tmp, &base, OsStr::new("git")), Ok(1_700_000_010));
            prop_assert!(peel_commit_sha_with(&tmp, "nonexistent_ref", OsStr::new("git")).is_err());
            prop_assert!(resolve_candidate_range_with(&tmp, "nonexistent_ref", OsStr::new("git")).is_err());
            prop_assert!(read_candidate_commits_with(&tmp, &["deadbeefdeadbeef".to_owned()], "bad", OsStr::new("git")).is_err());
            prop_assert!(read_commit_timestamp_with(&tmp, "deadbeefdeadbeef", OsStr::new("git")).is_err());

            // Shallow clone check + stub-git error propagation in candidate mode
            let shallow_dir = tmp.join("shallow-clone");
            let src_url = format!("file://{}", tmp.display());
            prop_assert!(run_git(&tmp, &["clone", "-q", "--depth=1", &src_url, &shallow_dir.to_string_lossy()]).is_ok());
            prop_assert!(run_with_baseline(&shallow_dir, &["--candidate".to_owned(), "HEAD".to_owned()], &base).is_err());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let log_stub = tmp.join("fake-git-log");
                prop_assert!(fs::write(&log_stub, "#!/bin/sh\ncase \"$*\" in *\" log \"*) echo boom >&2; exit 1;; esac\nexec git \"$@\"\n").is_ok());
                drop(fs::set_permissions(&log_stub, fs::Permissions::from_mode(0o755)));
                prop_assert!(run_with_baseline_and_git(&tmp, &cand_args, &base, log_stub.as_os_str()).is_err());

                let shallow_stub = tmp.join("fake-git-shallow");
                prop_assert!(fs::write(&shallow_stub, "#!/bin/sh\necho maybe\n").is_ok());
                drop(fs::set_permissions(&shallow_stub, fs::Permissions::from_mode(0o755)));
                prop_assert!(ensure_not_shallow_with(&tmp, shallow_stub.as_os_str()).is_err());

                let revs_stub = tmp.join("fake-git-revs");
                prop_assert!(fs::write(&revs_stub, "#!/bin/sh\necho not-hex\n").is_ok());
                drop(fs::set_permissions(&revs_stub, fs::Permissions::from_mode(0o755)));
                prop_assert!(resolve_candidate_range_with(&tmp, "HEAD", revs_stub.as_os_str()).is_err());

                if let Ok(base_sha) = crate::domain::FullGitSha::try_new(base.clone()) {
                    let missing = OsStr::new("/nonexistent/symbiote-missing-git");
                    prop_assert!(super::load_plan_task_ids_from_git_commit_strict(&tmp, &base_sha, missing).is_err());
                    let ls_fail = tmp.join("fake-git-ls-fail");
                    prop_assert!(fs::write(&ls_fail, "#!/bin/sh\ncase \"$*\" in *\"ls-tree\"*) echo boom >&2; exit 1;; esac\nexec git \"$@\"\n").is_ok());
                    drop(fs::set_permissions(&ls_fail, fs::Permissions::from_mode(0o755)));
                    prop_assert!(super::load_plan_task_ids_from_git_commit_strict(&tmp, &base_sha, ls_fail.as_os_str()).is_err());
                }
            }
            // External non-base parent lookup via moved base (`head..feat` checks `base` via `read_commit_timestamp_with`).
            let head_sha = run_git(&tmp, &["rev-parse", "HEAD"]);
            prop_assert!(head_sha.is_ok());
            if let Ok(head) = head_sha {
                prop_assert!(run_git(&tmp, &["checkout", "-q", "-b", "feat", &base]).is_ok());
                prop_assert!(fs::write(tmp.join("f.txt"), "f\n").is_ok());
                prop_assert!(run_git(&tmp, &["add", "f.txt"]).is_ok());
                prop_assert!(run_git_env(
                    &tmp,
                    &[("GIT_AUTHOR_DATE", "1700000025 +0000"), ("GIT_COMMITTER_DATE", "1700000025 +0000")],
                    &["commit", "-q", "-m", "Add feat on moved base\n\nTask: T-ONE"],
                ).is_ok());
                prop_assert_eq!(
                    run_with_baseline(&tmp, &["--candidate".to_owned(), format!("{head}..HEAD")], &base),
                    Ok(1)
                );
                prop_assert!(run_git(&tmp, &["checkout", "-q", "-"]).is_ok());
            }
            // run() with explicit range exercises top-level run()
            prop_assert!(run(&tmp, &exp_range).is_ok());
            // Bad range -> git log non-zero
            prop_assert!(run_with_baseline(&tmp, &["nonexistent_ref..HEAD".to_owned()], &base).is_err());
            // Non-ancestor baseline -> merge-base failure
            prop_assert!(run_with_baseline(&tmp, &[], DEFAULT_COMMIT_MSG_BASELINE).is_err());
            // Missing git binary -> spawn errors across all git helpers
            let missing_git = OsStr::new("/nonexistent/symbiote-missing-git");
            prop_assert!(run_with_baseline_and_git(&tmp, &[], &base, missing_git).is_err());
            prop_assert!(run_with_baseline_and_git(&tmp, &exp_range, &base, missing_git).is_err());
            prop_assert!(run_with_baseline_and_git(&tmp, &cand_args, &base, missing_git).is_err());
            prop_assert!(ensure_not_shallow_with(&tmp, missing_git).is_err());
            prop_assert!(peel_commit_sha_with(&tmp, "HEAD", missing_git).is_err());
            prop_assert!(resolve_candidate_range_with(&tmp, "HEAD", missing_git).is_err());
            prop_assert!(read_candidate_commits_with(&tmp, &["HEAD".to_owned()], "HEAD", missing_git).is_err());
            prop_assert!(read_commit_timestamp_with(&tmp, &base, missing_git).is_err());
            // Invalid args fail in run_and_print_with and run_with_baseline_and_git
            prop_assert!(run_and_print_with(&tmp, &["--bad".to_owned()], &base, OsStr::new("git")).is_err());
            prop_assert!(run_with_baseline_and_git(&tmp, &["--bad".to_owned()], &base, OsStr::new("git")).is_err());

            // Bad commit in range fails validate_commit_message and candidate mode inside loop
            prop_assert!(fs::write(tmp.join("c.txt"), "3\n").is_ok());
            prop_assert!(run_git(&tmp, &["add", "c.txt"]).is_ok());
            prop_assert!(run_git_env(
                &tmp,
                &[("GIT_AUTHOR_DATE", "1700000030 +0000"), ("GIT_COMMITTER_DATE", "1700000030 +0000")],
                &["commit", "-q", "-m", "Broken commit without trailer"],
            ).is_ok());
            prop_assert!(run_with_baseline(&tmp, &[], &base).is_err());
            prop_assert!(run_and_print_with(&tmp, &[], &base, OsStr::new("git")).is_err());
            prop_assert!(run_with_baseline(&tmp, &cand_args, &base).is_err());
        }

        drop(fs::remove_dir_all(&tmp));
    }
}
