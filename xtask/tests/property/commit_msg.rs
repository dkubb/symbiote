use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

use proptest::prelude::*;

use super::{
    DEFAULT_COMMIT_MSG_BASELINE, load_plan_task_ids, parse_commit_range,
    parse_non_merge_commits_stdout, run, run_and_print_with, run_with_baseline,
    run_with_baseline_and_git, short_commit_sha, validate_commit_message,
};
use crate::domain::{AtomicCommitVerb, TaskId};

fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| format!("git spawn failed: {err}"))?;
    if !out.status.success() {
        return Err(format!("git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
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

        // parse_commit_range: empty, explicit, blank, leading-dash, extra args
        prop_assert!(parse_commit_range(&[]).is_ok());
        prop_assert!(parse_commit_range(&["HEAD~1..HEAD".to_owned()]).is_ok());
        prop_assert!(parse_commit_range(&["   ".to_owned()]).is_err());
        prop_assert!(parse_commit_range(&["--bad".to_owned()]).is_err());
        prop_assert!(parse_commit_range(&["a".to_owned(), "b".to_owned()]).is_err());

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

        // parse_non_merge_commits_stdout: empty, valid, malformed record, invalid UTF-8
        prop_assert_eq!(parse_non_merge_commits_stdout(Vec::new(), "r"), Ok(Vec::new()));
        let rec = format!("\n\x1e{short_id}\x1fAdd ok\n\nTask: {task_str}\x1e\n");
        let parsed = parse_non_merge_commits_stdout(rec.into_bytes(), "r");
        prop_assert!(parsed.is_ok());
        prop_assert!(parse_non_merge_commits_stdout(b"no-separator\x1e".to_vec(), "r").is_err());
        prop_assert!(parse_non_merge_commits_stdout(vec![0xff, 0xfe], "r").is_err());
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

        // Real tiny git repo exercising baseline ancestor check, explicit range, print helper, and errors
        prop_assert!(run_git(&tmp, &["init", "-q"]).is_ok());
        prop_assert!(run_git(&tmp, &["config", "user.email", "test@example.com"]).is_ok());
        prop_assert!(run_git(&tmp, &["config", "user.name", "Test"]).is_ok());
        prop_assert!(fs::write(tmp.join("a.txt"), "1\n").is_ok());
        prop_assert!(run_git(&tmp, &["add", "."]).is_ok());
        prop_assert!(run_git(&tmp, &["commit", "-q", "-m", "Add base\n\nTask: T-ONE"]).is_ok());
        let base_sha = run_git(&tmp, &["rev-parse", "HEAD"]);
        prop_assert!(base_sha.is_ok());
        prop_assert!(fs::write(tmp.join("b.txt"), "2\n").is_ok());
        prop_assert!(run_git(&tmp, &["add", "b.txt"]).is_ok());
        prop_assert!(run_git(&tmp, &["commit", "-q", "-m", "Add archived task commit\n\nTask: T-ARCH"]).is_ok());

        if let Ok(base) = base_sha {
            // Default range via baseline -> Ok(1)
            prop_assert_eq!(run_with_baseline(&tmp, &[], &base), Ok(1));
            prop_assert!(run_and_print_with(&tmp, &[], &base, OsStr::new("git")).is_ok());
            // Explicit range -> Ok
            let exp_range = vec![format!("{base}..HEAD")];
            prop_assert!(run_and_print_with(&tmp, &exp_range, &base, OsStr::new("git")).is_ok());
            // run() with explicit range exercises top-level run()
            prop_assert!(run(&tmp, &exp_range).is_ok());
            // Bad range -> git log non-zero
            prop_assert!(run_with_baseline(&tmp, &["nonexistent_ref..HEAD".to_owned()], &base).is_err());
            // Non-ancestor baseline -> merge-base failure
            prop_assert!(run_with_baseline(&tmp, &[], DEFAULT_COMMIT_MSG_BASELINE).is_err());
            // Missing git binary -> spawn errors on both merge-base and log
            let missing_git = OsStr::new("/nonexistent/symbiote-missing-git");
            prop_assert!(run_with_baseline_and_git(&tmp, &[], &base, missing_git).is_err());
            prop_assert!(run_with_baseline_and_git(&tmp, &exp_range, &base, missing_git).is_err());
            // Invalid args fail in run_and_print_with and run_with_baseline_and_git
            prop_assert!(run_and_print_with(&tmp, &["--bad".to_owned()], &base, OsStr::new("git")).is_err());
            prop_assert!(run_with_baseline_and_git(&tmp, &["--bad".to_owned()], &base, OsStr::new("git")).is_err());

            // Bad commit in range fails validate_commit_message inside loop
            prop_assert!(fs::write(tmp.join("c.txt"), "3\n").is_ok());
            prop_assert!(run_git(&tmp, &["add", "c.txt"]).is_ok());
            prop_assert!(run_git(&tmp, &["commit", "-q", "-m", "Broken commit without trailer"]).is_ok());
            prop_assert!(run_with_baseline(&tmp, &[], &base).is_err());
            prop_assert!(run_and_print_with(&tmp, &[], &base, OsStr::new("git")).is_err());
        }

        drop(fs::remove_dir_all(&tmp));
    }
}
