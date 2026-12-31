use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use proptest::prelude::*;

use super::{
    AuditContext, LiveProcessGuard, SeedOutcome, WorktreeAuditEntry, WorktreeCleanliness,
    WorktreeDisposition, WorktreeLockState, WorktreeMergeStatus, WorktreePresence, WorktreeRole,
    WtGcConfig, audit_worktrees_with, check_active_git_operations_with,
    check_git_status_cleanliness_with, check_hidden_index_flags_with,
    check_worktree_cleanliness_with, check_worktree_merged_with, classify_git_status_porcelain_z,
    classify_ls_files_v_z, classify_worktree, cleanup_note_for, collect_canonical_live_cwds,
    collect_proc_cwd_paths_in, cow_copy_with_timeout, dir_contains_git_marker, dir_size_bytes,
    ensure_no_symlink_components, env_files_match_primary_if_present, format_bytes,
    inspect_dir_entries_for_git_marker, is_commit_reachable_from_shared_ref_with,
    is_reproducible_ignored_path, is_work_creating_reflog_subject, list_worktrees_with,
    parse_head_reflog_z, parse_lsof_cwd_output, parse_worktree_list_porcelain_z, parse_wt_add_args,
    parse_wt_gc_args, path_overlaps_other_worktree, post_probe_state_unchanged,
    prepare_ignored_env_stage_dir, probe_live_process_cwds_os, read_branch_reflog_oids_with,
    regular_files_have_identical_bytes, remove_partial_path, remove_single_worktree_with,
    render_wt_gc_json, render_wt_gc_text, resolve_base_commit_with, resolve_path_against_cwd,
    reverify_worktree_still_removable_with, run_add, run_add_with, run_gc, run_gc_with,
    seed_target_dir_cow_with, seed_worktree_cow_with, shell_quote_single,
    verify_worktree_head_reflog_with, worktree_contains_nested_worktree, worktree_has_live_process,
    worktree_path_exists,
};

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

fn commit_and_merge(
    main_repo: &Path,
    wt: &Path,
    branch: &str,
    file: &str,
) -> Result<String, String> {
    fs::write(wt.join(file), format!("{branch}\n")).map_err(|e| format!("{e}"))?;
    run_git(wt, &["add", file])?;
    run_git(wt, &["commit", "-q", "-m", &format!("Add {file}")])?;
    run_git(main_repo, &["merge", "-q", "--no-ff", branch, "-m", &format!("Merge {branch}")])?;
    run_git(main_repo, &["rev-parse", "HEAD"])
}

#[cfg(unix)]
fn write_stub(dir: &Path, name: &str, body: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt as _;

    let path = dir.join(name);
    fs::write(&path, body).map_err(|err| format!("write stub: {err}"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("chmod stub: {err}"))?;
    Ok(path)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2))]

    #[test]
    fn worktree_classifier_parsers_and_formatters_preserve_safety_invariants(
        bytes in 0u64..1024,
        branch_slug in "[a-z0-9]{3,8}",
    ) {
        let guards = [
            LiveProcessGuard::NoneFound,
            LiveProcessGuard::ActiveInWorktree,
            LiveProcessGuard::ProbeFailed,
        ];
        let cleans = [
            WorktreeCleanliness::Clean,
            WorktreeCleanliness::Dirty,
            WorktreeCleanliness::StatusFailed,
        ];
        let merges = [
            WorktreeMergeStatus::MergedIntoBase,
            WorktreeMergeStatus::Unstarted,
            WorktreeMergeStatus::Unmerged,
            WorktreeMergeStatus::Unknown,
        ];
        for role in [WorktreeRole::Linked, WorktreeRole::Primary] {
            for lock in [WorktreeLockState::Unlocked, WorktreeLockState::Locked] {
                for presence in [
                    WorktreePresence::PresentHealthy,
                    WorktreePresence::HasNestedWorktree,
                    WorktreePresence::PresentPrunable,
                    WorktreePresence::MissingOnDisk,
                ] {
                    for g in guards {
                        for c in cleans {
                            for m in merges {
                                let d = classify_worktree(role, lock, presence, g, c, m);
                                let expected_removable = role == WorktreeRole::Linked
                                    && lock == WorktreeLockState::Unlocked
                                    && presence == WorktreePresence::PresentHealthy
                                    && g == LiveProcessGuard::NoneFound
                                    && c == WorktreeCleanliness::Clean
                                    && m == WorktreeMergeStatus::MergedIntoBase;
                                prop_assert_eq!(d.is_removable(), expected_removable);
                                prop_assert_ne!(d.wire_name(), "");
                                prop_assert_ne!(d.reason(), "");
                            }
                        }
                    }
                }
            }
        }

        prop_assert!(parse_wt_gc_args(&[]).is_ok());
        prop_assert!(parse_wt_gc_args(&["--base".to_owned(), branch_slug.clone(), "--json".to_owned(), "--apply".to_owned()]).is_ok());
        for bad in [
            vec!["--base".to_owned()],
            vec!["--base".to_owned(), "  ".to_owned()],
            vec!["--base".to_owned(), "-x".to_owned()],
            vec!["--base".to_owned(), "a".to_owned(), "--base".to_owned(), "b".to_owned()],
            vec!["--nope".to_owned()],
        ] {
            prop_assert!(parse_wt_gc_args(&bad).is_err());
        }

        prop_assert!(parse_wt_add_args(&["/tmp/a".to_owned(), "--branch".to_owned(), branch_slug.clone(), "--base".to_owned(), "main".to_owned(), "--from".to_owned(), "/tmp/s".to_owned()]).is_ok());
        prop_assert!(parse_wt_add_args(&["/tmp/a".to_owned(), "--existing".to_owned(), branch_slug.clone(), "--no-seed".to_owned()]).is_ok());
        prop_assert!(parse_wt_add_args(&["/tmp/a".to_owned(), "--detach".to_owned()]).is_ok());
        for bad in [
            vec![],
            vec!["--branch".to_owned()],
            vec!["--branch".to_owned(), "-x".to_owned()],
            vec!["/tmp/a".to_owned(), "--existing".to_owned()],
            vec!["/tmp/a".to_owned(), "--detach".to_owned(), "--base".to_owned()],
            vec!["/tmp/a".to_owned(), "--detach".to_owned(), "--from".to_owned()],
            vec!["/tmp/a".to_owned()],
            vec!["/tmp/a".to_owned(), "--branch".to_owned(), "a".to_owned(), "--detach".to_owned()],
            vec!["/tmp/a".to_owned(), "--branch".to_owned(), "a".to_owned(), "--branch".to_owned(), "b".to_owned()],
            vec!["/tmp/a".to_owned(), "--existing".to_owned(), "a".to_owned(), "--existing".to_owned(), "b".to_owned()],
            vec!["/tmp/a".to_owned(), "--existing".to_owned(), "a".to_owned(), "--base".to_owned(), "m".to_owned()],
            vec!["/tmp/a".to_owned(), "--detach".to_owned(), "--base".to_owned(), "a".to_owned(), "--base".to_owned(), "b".to_owned()],
            vec!["/tmp/a".to_owned(), "--detach".to_owned(), "--from".to_owned(), "a".to_owned(), "--from".to_owned(), "b".to_owned()],
            vec!["/tmp/a".to_owned(), "--detach".to_owned(), "--bad".to_owned()],
            vec!["/tmp/a".to_owned(), "dup".to_owned(), "--detach".to_owned()],
            vec!["   ".to_owned(), "--detach".to_owned()],
        ] {
            prop_assert!(parse_wt_add_args(&bad).is_err());
        }

        let raw = b"worktree /r\0HEAD 1111\0branch refs/heads/main\0\0worktree /w\0HEAD 2222\0detached\0locked why\0prunable gone\0\0worktree /x\0HEAD 3333\0branch custom\0locked\0prunable\0";
        prop_assert!(parse_worktree_list_porcelain_z(raw).is_ok());
        prop_assert!(parse_worktree_list_porcelain_z(&[0xff, 0xfe]).is_err());
        prop_assert!(parse_worktree_list_porcelain_z(b"HEAD 1111\0").is_err());
        prop_assert_eq!(
            parse_lsof_cwd_output(b"p1\nn/a\r\nn\nn/b-\\xc3\\xA9\\\\c\n"),
            Ok(vec![PathBuf::from("/a"), PathBuf::from("/b-é\\c")])
        );
        prop_assert!(parse_lsof_cwd_output(b"n/x\\xzz\n").is_err());
        prop_assert!(parse_lsof_cwd_output(b"n/x\\x\n").is_err());
        prop_assert!(parse_lsof_cwd_output(b"n/x\\x0\n").is_err());
        prop_assert!(parse_lsof_cwd_output(b"n/x\\x0z\n").is_err());
        prop_assert!(parse_lsof_cwd_output(b"n/x\\n\n").is_err());
        let oid_a = "a".repeat(40);
        let reflog = format!("{oid_a}\x1fcommit: ok\0");
        prop_assert_eq!(parse_head_reflog_z(reflog.as_bytes()).map(|v| v.len()), Ok(1));
        prop_assert!(parse_head_reflog_z(&[0xff, 0xfe]).is_err());
        prop_assert!(parse_head_reflog_z(b"").is_err());
        prop_assert!(parse_head_reflog_z(b"bad\0").is_err());
        prop_assert!(parse_head_reflog_z(b"gpg: sig\x1fcommit: x\0").is_err());
        prop_assert!(is_work_creating_reflog_subject("commit: x"));
        prop_assert!(is_work_creating_reflog_subject("merge f: Merge made"));
        prop_assert!(!is_work_creating_reflog_subject("merge main: Fast-forward"));
        prop_assert!(!is_work_creating_reflog_subject("cherry-pick: fast-forward"));
        prop_assert!(!is_work_creating_reflog_subject("reset: moving"));
        prop_assert_eq!(shell_quote_single("/a'b c"), "'/a'\\''b c'");
        prop_assert_eq!(resolve_path_against_cwd(None, Path::new("/r"), Path::new("w")), PathBuf::from("/r/w"));
        prop_assert_eq!(resolve_path_against_cwd(Some(Path::new("/c")), Path::new("/r"), Path::new("w")), PathBuf::from("/c/w"));
        prop_assert!(format_bytes(bytes).ends_with(" B"));
        prop_assert!(format_bytes(bytes + 1024).ends_with(" KiB"));
        prop_assert!(format_bytes(bytes + 1024 * 1024).ends_with(" MiB"));
        prop_assert!(format_bytes(bytes + 1024 * 1024 * 1024).ends_with(" GiB"));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1))]

    #[test]
    fn wt_gc_and_wt_add_real_repo_and_error_paths_hold_invariants(
        tag in "[a-z0-9]{3,7}",
    ) {
        let root = std::env::temp_dir().join(format!("xtask-wt-prop-{}-{tag}", std::process::id()));
        drop(fs::remove_dir_all(&root));
        let main_repo = root.join("main");
        prop_assert!(fs::create_dir_all(&main_repo).is_ok());

        prop_assert!(run_git(&main_repo, &["init", "-q", "-b", "main"]).is_ok());
        prop_assert!(run_git(&main_repo, &["config", "user.email", "t@e"]).is_ok());
        prop_assert!(run_git(&main_repo, &["config", "user.name", "T"]).is_ok());
        prop_assert!(fs::write(main_repo.join(".gitignore"), "target/\nxtask/target/\n.tools/\n.env\n.env.local\n*.log\n").is_ok());
        prop_assert!(fs::write(main_repo.join("a.txt"), "1\n").is_ok());
        prop_assert!(run_git(&main_repo, &["add", "."]).is_ok());
        prop_assert!(run_git(&main_repo, &["commit", "-q", "-m", "Add base"]).is_ok());
        let init_sha = run_git(&main_repo, &["rev-parse", "HEAD"]);
        prop_assert!(init_sha.is_ok());

        // Fake `/proc`, permission checks, live probe, canonicalization, and dir_size_bytes
        let proc_dir = root.join("proc");
        prop_assert!(fs::create_dir_all(proc_dir.join("42")).is_ok());
        prop_assert!(fs::create_dir_all(proc_dir.join("99")).is_ok());
        prop_assert!(fs::create_dir_all(proc_dir.join("abc")).is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            prop_assert!(std::os::unix::fs::symlink(&main_repo, proc_dir.join("42/cwd")).is_ok());
            prop_assert!(collect_proc_cwd_paths_in(&proc_dir).is_ok());
            prop_assert!(fs::write(proc_dir.join("99/cwd"), "not-link").is_ok());
            prop_assert!(collect_proc_cwd_paths_in(&proc_dir).is_err());
            drop(fs::remove_file(proc_dir.join("99/cwd")));

            let p_dir = proc_dir.join("77");
            prop_assert!(fs::create_dir_all(&p_dir).is_ok());
            prop_assert!(std::os::unix::fs::symlink(&main_repo, p_dir.join("cwd")).is_ok());
            drop(fs::set_permissions(&p_dir, fs::Permissions::from_mode(0o000)));
            let r_skipped = collect_proc_cwd_paths_in(&proc_dir);
            drop(fs::set_permissions(&p_dir, fs::Permissions::from_mode(0o700)));
            prop_assert!(r_skipped.is_ok());

            let empty_proc = root.join("empty-proc");
            prop_assert!(fs::create_dir_all(&empty_proc).is_ok());
            prop_assert!(collect_proc_cwd_paths_in(&empty_proc).is_err());
        }
        prop_assert!(collect_proc_cwd_paths_in(&root.join("no-proc")).is_err());
        prop_assert!(probe_live_process_cwds_os().is_ok());
        #[cfg(target_os = "macos")]
        {
            prop_assert!(super::probe_live_process_cwds_macos_with(OsStr::new("/nonexistent/lsof")).is_err());
            prop_assert!(super::probe_live_process_cwds_macos_with(OsStr::new("false")).is_err());
        }
        let cwds = collect_canonical_live_cwds(Some(&main_repo), Some(&main_repo), &|| Ok(Vec::new()));
        prop_assert!(cwds.is_ok());
        if let Ok(c) = cwds {
            prop_assert!(worktree_has_live_process(&main_repo, &c));
        }
        prop_assert!(collect_canonical_live_cwds(None, None, &|| Ok(Vec::new())).is_ok());
        prop_assert!(collect_canonical_live_cwds(None, None, &|| Err("e".to_owned())).is_err());
        prop_assert!(post_probe_state_unchanged(Some("a"), Some("a"), b"r", Some(b"r"), true, true, true));
        prop_assert!(!post_probe_state_unchanged(Some("a"), Some("b"), b"r", Some(b"r"), true, true, true));
        prop_assert!(!post_probe_state_unchanged(Some("a"), Some("a"), b"r", Some(b"x"), true, true, true));
        prop_assert!(!post_probe_state_unchanged(Some("a"), Some("a"), b"r", Some(b"r"), true, false, true));
        prop_assert!(!post_probe_state_unchanged(Some("a"), Some("a"), b"r", Some(b"r"), true, true, false));

        prop_assert!(fs::write(main_repo.join(".env"), "A=1\n").is_ok());
        prop_assert!(fs::write(main_repo.join(".env.local"), "B=2\n").is_ok());
        prop_assert!(fs::create_dir_all(main_repo.join(".tools")).is_ok());
        prop_assert!(fs::write(main_repo.join(".tools/z"), "z").is_ok());
        prop_assert!(fs::create_dir_all(main_repo.join("target/debug")).is_ok());
        prop_assert!(fs::write(main_repo.join("target/debug/f"), "1234").is_ok());
        prop_assert!(fs::create_dir_all(main_repo.join("target/release")).is_ok());
        prop_assert!(fs::write(main_repo.join("target/release/f"), "56").is_ok());
        prop_assert!(fs::create_dir_all(main_repo.join("target/tmp")).is_ok());
        prop_assert!(fs::create_dir_all(main_repo.join("xtask/target/debug")).is_ok());
        prop_assert!(fs::write(main_repo.join("xtask/target/debug/x"), "12").is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            prop_assert!(std::os::unix::fs::symlink(main_repo.join(".env"), main_repo.join("target/sl")).is_ok());
            let unr = main_repo.join("target/unr");
            prop_assert!(fs::create_dir_all(&unr).is_ok());
            drop(fs::set_permissions(&unr, fs::Permissions::from_mode(0o000)));
            let sz = dir_size_bytes(&main_repo.join("target"));
            drop(fs::set_permissions(&unr, fs::Permissions::from_mode(0o700)));
            drop(fs::remove_dir(&unr));
            prop_assert_eq!(sz, 6);
        }
        prop_assert_eq!(dir_size_bytes(&root.join("no-such")), 0);
        prop_assert_eq!(dir_size_bytes(&main_repo.join(".env")), 4);
        #[cfg(unix)]
        prop_assert_eq!(dir_size_bytes(&main_repo.join("target/sl")), 0);

        if let Ok(init) = init_sha {
            prop_assert!(run_git(&main_repo, &["branch", "ex-br"]).is_ok());
            let wt0 = root.join("wt0");
            let wt1 = root.join("wt1");
            let wt2 = root.join("wt2");
            let wt3 = root.join("wt3");
            let wt_dirty = root.join("wt-dirty");
            let wt_lock = root.join("wt-lock");
            let wt_unm = root.join("wt-unm");
            let wt_pr_pres = root.join("wt-pr-pres");
            let wt_miss = root.join("wt-miss");

            prop_assert!(run_add(&main_repo, &[wt0.to_string_lossy().into_owned(), "--branch".to_owned(), "b0".to_owned(), "--no-seed".to_owned()]).is_ok());
            prop_assert!(run_add(&main_repo, &[wt1.to_string_lossy().into_owned(), "--branch".to_owned(), "b1".to_owned(), "--base".to_owned(), init.clone()]).is_ok());
            prop_assert!(run_add(&main_repo, &[wt2.to_string_lossy().into_owned(), "--existing".to_owned(), "ex-br".to_owned(), "--no-seed".to_owned()]).is_ok());
            prop_assert!(run_add(&main_repo, &[wt3.to_string_lossy().into_owned(), "--detach".to_owned(), "--base".to_owned(), init, "--from".to_owned(), wt1.to_string_lossy().into_owned()]).is_ok());

            // Unignored `.env` check, nested worktree skipping, abandoned staging skipping, symlink ancestor rejection, atomic staging & warning paths
            prop_assert!(fs::create_dir_all(main_repo.join("target/.symbiote-seed-1-0")).is_ok());
            let nested_wt = main_repo.join("target/nested-wt");
            prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "--detach", &nested_wt.to_string_lossy()]).is_ok());
            let self_wt = main_repo.join("target/self-wt");
            prop_assert!(run_add(&main_repo, &[self_wt.to_string_lossy().into_owned(), "--detach".to_owned()]).is_ok());
            prop_assert!(!self_wt.join("target/nested-wt").exists());
            prop_assert!(!self_wt.join("target/self-wt").exists());
            prop_assert!(!self_wt.join("target/.symbiote-seed-1-0").exists());
            prop_assert!(!path_overlaps_other_worktree(
                &self_wt.join("target/debug"),
                &super::canonical_or_original(&self_wt),
                &super::canonical_or_original(&root.join("sib")),
                &[super::canonical_or_original(&main_repo), super::canonical_or_original(&self_wt)],
            ));
            prop_assert!(path_overlaps_other_worktree(
                &nested_wt.join("a.txt"),
                &super::canonical_or_original(&main_repo),
                &super::canonical_or_original(&root.join("sib")),
                &[super::canonical_or_original(&main_repo), super::canonical_or_original(&nested_wt)],
            ));
            prop_assert!(path_overlaps_other_worktree(
                &main_repo.join("target/debug"),
                &super::canonical_or_original(&root.join("other-src")),
                &super::canonical_or_original(&main_repo),
                &[],
            ));
            prop_assert!(run_git(&main_repo, &["worktree", "remove", "--force", &self_wt.to_string_lossy()]).is_ok());
            prop_assert!(run_git(&main_repo, &["worktree", "remove", "--force", &nested_wt.to_string_lossy()]).is_ok());
            drop(fs::remove_dir_all(main_repo.join("target/.symbiote-seed-1-0")));

            prop_assert!(fs::write(wt2.join(".gitignore"), "target/\n").is_ok());
            let unig = seed_worktree_cow_with(&main_repo, &wt2, &[], OsStr::new("git"), OsStr::new("cp"));
            prop_assert!(!unig.warnings.is_empty());
            prop_assert!(!wt2.join(".env").exists());
            prop_assert!(run_git(&wt2, &["checkout", "--", ".gitignore"]).is_ok());

            // Pre-existing file & dir destinations left untouched by atomic staging
            let stage_p = root.join("stage-p");
            prop_assert!(fs::create_dir_all(&stage_p).is_ok());
            let conc_dst = root.join("conc-dst");
            prop_assert!(fs::write(&conc_dst, "keep").is_ok());
            prop_assert!(cow_copy_with_timeout(OsStr::new("cp"), &main_repo.join(".env"), &conc_dst, &stage_p, Duration::from_secs(5)).is_err());
            let conc_dir = root.join("conc-dir");
            prop_assert!(fs::create_dir_all(&conc_dir).is_ok());
            prop_assert!(cow_copy_with_timeout(OsStr::new("cp"), &main_repo.join(".tools"), &conc_dir, &stage_p, Duration::from_secs(5)).is_err());
            prop_assert!(cow_copy_with_timeout(OsStr::new("cp"), &main_repo.join("no-such"), &root.join("fail-dst"), &stage_p, Duration::from_secs(5)).is_err());
            prop_assert!(cow_copy_with_timeout(OsStr::new("cp"), &main_repo.join(".env"), &root.join("fail-dst"), &root.join("missing-stage-p"), Duration::from_secs(5)).is_err());

            // Unignored `target/` blocks `.env` secret staging cleanly
            prop_assert!(fs::write(wt2.join(".gitignore"), ".env\n").is_ok());
            let no_stage = seed_worktree_cow_with(&main_repo, &wt2, &[], OsStr::new("git"), OsStr::new("cp"));
            prop_assert!(no_stage.warnings.iter().any(|w| w.contains("secret staging")));
            prop_assert!(run_git(&wt2, &["checkout", "--", ".gitignore"]).is_ok());
            // Empty source dir exercises absent `.env` and `.tools` branches
            let empty_src = root.join("empty-src");
            prop_assert!(fs::create_dir_all(&empty_src).is_ok());
            let empty_seed = seed_worktree_cow_with(&empty_src, &wt2, &[], OsStr::new("git"), OsStr::new("cp"));
            prop_assert!(empty_seed.seeded.is_empty());

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let out = root.join("out");
                prop_assert!(fs::create_dir_all(&out).is_ok());
                prop_assert!(std::os::unix::fs::symlink(&out, wt0.join("target")).is_ok());
                prop_assert!(ensure_no_symlink_components(&wt0, &["target"]).is_err());
                prop_assert!(prepare_ignored_env_stage_dir(&wt0, OsStr::new("git")).is_err());
                let mut o = SeedOutcome::default();
                seed_target_dir_cow_with(&main_repo, &wt0, &["target"], "target", &[], OsStr::new("git"), OsStr::new("cp"), &mut o);
                prop_assert_eq!(o.warnings.len(), 1);
                drop(fs::remove_file(wt0.join("target")));
                prop_assert!(fs::write(wt0.join("target"), "blocking").is_ok());
                prop_assert!(prepare_ignored_env_stage_dir(&wt0, OsStr::new("git")).is_err());
                drop(fs::remove_file(wt0.join("target")));

                // Unreadable source target & blocked dest dir
                let unr_s = root.join("unr-s");
                prop_assert!(fs::create_dir_all(unr_s.join("target")).is_ok());
                drop(fs::set_permissions(unr_s.join("target"), fs::Permissions::from_mode(0o000)));
                let mut uo = SeedOutcome::default();
                seed_target_dir_cow_with(&unr_s, &wt0, &["target"], "target", &[], OsStr::new("git"), OsStr::new("cp"), &mut uo);
                drop(fs::set_permissions(unr_s.join("target"), fs::Permissions::from_mode(0o700)));
                prop_assert_eq!(uo.warnings.len(), 1);

                let blk_d = root.join("blk-d");
                prop_assert!(run_add(&main_repo, &[blk_d.to_string_lossy().into_owned(), "--detach".to_owned(), "--no-seed".to_owned()]).is_ok());
                prop_assert!(fs::write(blk_d.join("xtask"), "f").is_ok());
                let mut bo = SeedOutcome::default();
                seed_target_dir_cow_with(&main_repo, &blk_d, &["xtask", "target"], "xtask/target", &[], OsStr::new("git"), OsStr::new("cp"), &mut bo);
                prop_assert_eq!(bo.warnings.len(), 1);
                prop_assert!(run_git(&main_repo, &["worktree", "remove", "--force", &blk_d.to_string_lossy()]).is_ok());

                // Read-only parent triggers cleanup_note_for error, noop cp triggers rename error
                let ro_p = root.join("ro-p");
                prop_assert!(fs::create_dir_all(&ro_p).is_ok());
                let stuck = ro_p.join("s");
                prop_assert!(fs::write(&stuck, "x").is_ok());
                drop(fs::set_permissions(&ro_p, fs::Permissions::from_mode(0o555)));
                let cnote = cleanup_note_for(&stuck);
                drop(fs::set_permissions(&ro_p, fs::Permissions::from_mode(0o755)));
                prop_assert!(cnote.contains("cleanup failed"));

                if let Ok(noop) = write_stub(&root, "noop-cp", "#!/bin/sh\nexit 0\n") {
                    prop_assert!(cow_copy_with_timeout(noop.as_os_str(), &main_repo.join(".env"), &root.join("no-stage"), &stage_p, Duration::from_secs(5)).is_err());
                }

                // Timeout partial copy cleanup
                if let Ok(slow) = write_stub(&root, "slow-cp", "#!/bin/sh\neval \"dst=\\$$#\"\necho p > \"$dst\"\nexec sleep 3\n") {
                    let td = root.join("td");
                    prop_assert!(cow_copy_with_timeout(slow.as_os_str(), &main_repo.join(".env"), &td, &stage_p, Duration::from_secs(1)).is_err());
                    prop_assert!(!td.exists());
                }
                if let Ok(fl) = write_stub(&root, "g-fail-list-add", "#!/bin/sh\ncase \"$*\" in *\"worktree list\"*) exit 1;; esac\nexec git \"$@\"\n") {
                    let wt_fl = root.join("wt-fl");
                    prop_assert!(run_add_with(&main_repo, None, &[wt_fl.to_string_lossy().into_owned(), "--detach".to_owned()], fl.as_os_str(), OsStr::new("cp")).is_ok());
                    prop_assert!(!wt_fl.join(".env").exists());
                }
            }

            let pf = root.join("pf");
            let pd = root.join("pd");
            prop_assert!(fs::write(&pf, "x").is_ok());
            prop_assert!(fs::create_dir_all(&pd).is_ok());
            prop_assert!(remove_partial_path(&pf).is_ok());
            prop_assert!(remove_partial_path(&pd).is_ok());
            prop_assert!(remove_partial_path(&root.join("no-such-p")).is_ok());

            prop_assert!(run_add(&main_repo, &[wt1.to_string_lossy().into_owned(), "--detach".to_owned()]).is_err());
            prop_assert!(run_add(&main_repo, &[root.join("wtx").to_string_lossy().into_owned(), "--detach".to_owned(), "--from".to_owned(), root.join("nope").to_string_lossy().into_owned()]).is_err());
            prop_assert!(run_add(&main_repo, &[root.join("wtx").to_string_lossy().into_owned(), "--existing".to_owned(), "nope".to_owned()]).is_err());
            prop_assert!(run_add(&main_repo, &[root.join("wtx").to_string_lossy().into_owned(), "--branch".to_owned(), "main".to_owned(), "--no-seed".to_owned()]).is_err());
            prop_assert!(run_add_with(&main_repo, None, &[], OsStr::new("git"), OsStr::new("cp")).is_err());
            prop_assert!(run_add_with(&main_repo, None, &[root.join("wtx").to_string_lossy().into_owned(), "--existing".to_owned(), "main".to_owned()], OsStr::new("/nonexistent/git"), OsStr::new("cp")).is_err());
            prop_assert!(run_add_with(&main_repo, None, &[root.join("wtx").to_string_lossy().into_owned(), "--detach".to_owned(), "--no-seed".to_owned()], OsStr::new("/nonexistent/git"), OsStr::new("cp")).is_err());
            let wt_warn = root.join("wt-warn");
            prop_assert!(run_add_with(&main_repo, None, &[wt_warn.to_string_lossy().into_owned(), "--detach".to_owned()], OsStr::new("git"), OsStr::new("/nonexistent/cp")).is_ok());
            let subdir = main_repo.join("sub");
            prop_assert!(fs::create_dir_all(&subdir).is_ok());
            prop_assert!(run_add_with(&main_repo, Some(&subdir), &["../../wt-rel".to_owned(), "--detach".to_owned(), "--from".to_owned(), "..".to_owned()], OsStr::new("git"), OsStr::new("cp")).is_ok());
            prop_assert!(root.join("wt-rel/target/debug/f").is_file());
            drop(fs::remove_dir_all(&subdir));
            prop_assert!(cow_copy_with_timeout(OsStr::new("/nonexistent/cp"), &main_repo.join(".env"), &wt2.join("c"), &stage_p, Duration::from_secs(5)).is_err());
            let mut skipped = SeedOutcome::default();
            seed_target_dir_cow_with(&main_repo, &wt1, &[".env"], ".env", &[], OsStr::new("git"), OsStr::new("cp"), &mut skipped);
            let reseed = seed_worktree_cow_with(&main_repo, &wt1, &[], OsStr::new("git"), OsStr::new("cp"));
            prop_assert!(reseed.seeded.is_empty());

            // Cleanliness, nested `.git` marker, bare repo (incl. symlink HEAD), EIO fail-closed, env match, index-flag, and porcelain-z checks
            for p in ["target", "xtask/target", ".tools", "target/a", "xtask/target/a", ".tools/a", ".env", ".env.local"] {
                prop_assert!(is_reproducible_ignored_path(p, &main_repo, &wt1));
            }
            prop_assert!(env_files_match_primary_if_present(&main_repo, &wt1));
            let mut eio = std::iter::once(Err(std::io::Error::other("EIO")));
            prop_assert!(inspect_dir_entries_for_git_marker(&mut eio, &mut Vec::new()));
            prop_assert!(!dir_contains_git_marker(&wt1.join(".env")));
            prop_assert!(!dir_contains_git_marker(&wt1.join("no-such-dir")));
            prop_assert!(dir_contains_git_marker(&wt1.join(".env/child")));
            prop_assert!(fs::create_dir_all(wt1.join(".tools/sub-repo/.git")).is_ok());
            prop_assert!(dir_contains_git_marker(&wt1.join(".tools")));
            prop_assert!(!is_reproducible_ignored_path(".tools/", &main_repo, &wt1));
            drop(fs::remove_dir_all(wt1.join(".tools/sub-repo")));
            let bare_r = wt1.join(".tools/bare.git");
            prop_assert!(fs::create_dir_all(&bare_r).is_ok());
            prop_assert!(run_git(&bare_r, &["init", "-q", "--bare", "-b", "main"]).is_ok());
            prop_assert!(dir_contains_git_marker(&wt1.join(".tools")));
            #[cfg(unix)]
            {
                drop(fs::remove_file(bare_r.join("HEAD")));
                prop_assert!(std::os::unix::fs::symlink("refs/heads/main", bare_r.join("HEAD")).is_ok());
                prop_assert!(dir_contains_git_marker(&wt1.join(".tools")));
            }
            drop(fs::remove_dir_all(&bare_r));
            let ho = wt1.join(".tools/head-only");
            prop_assert!(fs::create_dir_all(&ho).is_ok());
            prop_assert!(fs::write(ho.join("HEAD"), "ref: refs/heads/main\n").is_ok());
            prop_assert!(!dir_contains_git_marker(&ho));
            prop_assert!(fs::create_dir_all(ho.join("objects")).is_ok());
            prop_assert!(!dir_contains_git_marker(&ho));
            drop(fs::remove_dir_all(&ho));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let unr_t = wt1.join(".tools/unr-git");
                prop_assert!(fs::create_dir_all(&unr_t).is_ok());
                drop(fs::set_permissions(&unr_t, fs::Permissions::from_mode(0o000)));
                prop_assert!(dir_contains_git_marker(&wt1.join(".tools")));
                drop(fs::set_permissions(&unr_t, fs::Permissions::from_mode(0o700)));
                drop(fs::remove_dir_all(&unr_t));
                let ro_ns = wt1.join(".tools/ro-ns");
                prop_assert!(fs::create_dir_all(ro_ns.join("c")).is_ok());
                drop(fs::set_permissions(&ro_ns, fs::Permissions::from_mode(0o444)));
                prop_assert!(dir_contains_git_marker(&wt1.join(".tools")));
                drop(fs::set_permissions(&ro_ns, fs::Permissions::from_mode(0o700)));
                drop(fs::remove_dir_all(&ro_ns));
            }
            prop_assert!(!is_reproducible_ignored_path("other.log", &main_repo, &wt1));
            prop_assert!(!regular_files_have_identical_bytes(&main_repo.join("nope"), &wt1.join(".env")));
            prop_assert!(!regular_files_have_identical_bytes(&main_repo.join(".env"), &wt1.join("nope")));
            prop_assert!(!regular_files_have_identical_bytes(&main_repo, &wt1));
            prop_assert!(!regular_files_have_identical_bytes(&main_repo.join(".env"), &wt1));
            prop_assert!(worktree_path_exists(&main_repo.join(".env/child")));
            prop_assert_eq!(check_active_git_operations_with(&main_repo, OsStr::new("git")), WorktreeCleanliness::Clean);
            prop_assert!(fs::write(wt1.join(".env"), "A=2\n").is_ok());
            prop_assert!(!env_files_match_primary_if_present(&main_repo, &wt1));
            prop_assert!(!regular_files_have_identical_bytes(&main_repo.join(".env"), &wt1.join(".env")));
            prop_assert!(fs::write(wt1.join(".env"), "A=LONG\n").is_ok());
            prop_assert!(!regular_files_have_identical_bytes(&main_repo.join(".env"), &wt1.join(".env")));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                prop_assert!(fs::write(wt1.join(".env"), "A=1\n").is_ok());
                drop(fs::set_permissions(wt1.join(".env"), fs::Permissions::from_mode(0o000)));
                prop_assert!(!regular_files_have_identical_bytes(&main_repo.join(".env"), &wt1.join(".env")));
                drop(fs::set_permissions(wt1.join(".env"), fs::Permissions::from_mode(0o600)));
            }

            prop_assert_eq!(classify_git_status_porcelain_z(&[0xff, 0xfe], &main_repo, &wt1), WorktreeCleanliness::StatusFailed);
            prop_assert_eq!(classify_git_status_porcelain_z(b" M a.txt\0", &main_repo, &wt1), WorktreeCleanliness::Dirty);
            prop_assert_eq!(classify_git_status_porcelain_z(b"!! other.log\0", &main_repo, &wt1), WorktreeCleanliness::Dirty);
            prop_assert_eq!(classify_git_status_porcelain_z(b"!! target/\0!! .env\0", &main_repo, &wt1), WorktreeCleanliness::Clean);
            prop_assert_eq!(classify_ls_files_v_z(&[0xff, 0xfe], &wt1), WorktreeCleanliness::StatusFailed);
            prop_assert_eq!(classify_ls_files_v_z(b"bad\0", &wt1), WorktreeCleanliness::StatusFailed);
            prop_assert_eq!(classify_ls_files_v_z(b" empty\0", &wt1), WorktreeCleanliness::StatusFailed);
            prop_assert_eq!(classify_ls_files_v_z(b"h a.txt\0", &wt1), WorktreeCleanliness::Dirty);
            prop_assert_eq!(classify_ls_files_v_z(b"S a.txt\0", &wt1), WorktreeCleanliness::Dirty);
            prop_assert_eq!(classify_ls_files_v_z(b"S absent.txt\0H a.txt\0", &wt1), WorktreeCleanliness::Clean);

            // Commit & merge wt1 so it has real history; wt0 stays unstarted; wt3 gets nested child.
            let merged_base = commit_and_merge(&main_repo, &wt1, "b1", "m1.txt");
            prop_assert!(merged_base.is_ok());
            let base = merged_base.unwrap_or_default();

            prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-dirty", &wt_dirty.to_string_lossy()]).is_ok());
            prop_assert!(fs::write(wt_dirty.join("d.txt"), "x").is_ok());
            prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-lock", &wt_lock.to_string_lossy()]).is_ok());
            prop_assert!(run_git(&main_repo, &["worktree", "lock", &wt_lock.to_string_lossy()]).is_ok());
            prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-unm", &wt_unm.to_string_lossy()]).is_ok());
            prop_assert!(fs::write(wt_unm.join("u.txt"), "u").is_ok());
            prop_assert!(run_git(&wt_unm, &["add", "u.txt"]).is_ok());
            prop_assert!(run_git(&wt_unm, &["commit", "-q", "-m", "Add u"]).is_ok());
            prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-pr-pres", &wt_pr_pres.to_string_lossy()]).is_ok());
            prop_assert!(fs::remove_file(wt_pr_pres.join(".git")).is_ok());
            prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-miss", &wt_miss.to_string_lossy()]).is_ok());
            prop_assert!(fs::remove_dir_all(&wt_miss).is_ok());
            let wt_inner = wt3.join("target/inner");
            prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-inner", &wt_inner.to_string_lossy()]).is_ok());
            prop_assert!(worktree_contains_nested_worktree(&wt3, &[super::canonical_or_original(&wt_inner)]));

            if let Ok(rb) = run_git(&wt1, &["rev-parse", "--git-path", "rebase-merge"]) {
                let p = if Path::new(&rb).is_absolute() { PathBuf::from(rb) } else { wt1.join(rb) };
                prop_assert!(fs::create_dir_all(&p).is_ok());
                prop_assert_eq!(check_worktree_cleanliness_with(&main_repo, &wt1, OsStr::new("git")), WorktreeCleanliness::Dirty);
                drop(fs::remove_dir_all(&p));
            }
            prop_assert!(run_git(&wt1, &["update-index", "--assume-unchanged", "a.txt"]).is_ok());
            prop_assert_eq!(check_worktree_cleanliness_with(&main_repo, &wt1, OsStr::new("git")), WorktreeCleanliness::Dirty);
            prop_assert!(run_git(&wt1, &["update-index", "--no-assume-unchanged", "a.txt"]).is_ok());

            let dry_cfg = WtGcConfig { base_rev: base.clone(), json: false, apply: false };
            let probe_wt2 = || Ok(vec![wt2.clone()]);
            let dry = audit_worktrees_with(&main_repo, &dry_cfg, OsStr::new("git"), None, &probe_wt2);
            prop_assert!(dry.is_ok());
            if let Ok(r) = dry {
                prop_assert!(!render_wt_gc_text(&r).is_empty());
                prop_assert!(!render_wt_gc_json(&r).is_empty());
            }
            let fail_probe = audit_worktrees_with(&main_repo, &dry_cfg, OsStr::new("git"), None, &|| Err("no".to_owned()));
            prop_assert!(fail_probe.is_ok());
            if let Ok(r) = fail_probe {
                prop_assert!(render_wt_gc_text(&r).contains("live-process probe failed"));
            }

            // Race skip, reverify boundaries, and real apply
            let ctx = AuditContext {
                repo_root: &main_repo,
                primary_root: &main_repo,
                base_sha: &base,
                base_is_durable: true,
                git_program: OsStr::new("git"),
                remove_timeout: Duration::from_secs(30),
            };
            let missing_e = WorktreeAuditEntry {
                path: root.join("unreg"),
                head_sha: Some(base.clone()),
                branch: None,
                disposition: WorktreeDisposition::RemovableMerged,
                target_bytes: 0,
            };
            prop_assert_eq!(reverify_worktree_still_removable_with(&ctx, &missing_e, None, &|| Ok(Vec::new())), Ok(false));
            let stale_e = WorktreeAuditEntry { path: wt1.clone(), head_sha: Some("0000".to_owned()), ..missing_e };
            prop_assert_eq!(reverify_worktree_still_removable_with(&ctx, &stale_e, None, &|| Ok(Vec::new())), Ok(false));

            let counter = AtomicUsize::new(0);
            let apply_cfg = WtGcConfig { base_rev: base.clone(), json: false, apply: true };
            let raced = audit_worktrees_with(&main_repo, &apply_cfg, OsStr::new("git"), None, &|| {
                if counter.fetch_add(1, Ordering::Relaxed) == 0 { Ok(vec![wt2.clone()]) } else { Ok(vec![wt1.clone()]) }
            });
            prop_assert!(raced.is_ok());
            if let Ok(r) = raced {
                prop_assert!(!r.skipped_changed_paths.is_empty());
                prop_assert!(!render_wt_gc_json(&r).is_empty());
            }

            let applied = audit_worktrees_with(&main_repo, &apply_cfg, OsStr::new("git"), None, &probe_wt2);
            prop_assert!(applied.is_ok());
            if let Ok(r) = applied {
                prop_assert!(!wt1.exists());
                prop_assert!(wt0.is_dir() && wt2.is_dir() && wt3.is_dir() && wt_inner.is_dir());
                prop_assert!(wt_dirty.is_dir() && wt_lock.is_dir() && wt_unm.is_dir() && wt_pr_pres.is_dir());
                prop_assert!(render_wt_gc_text(&r).contains("removed"));
                prop_assert!(!render_wt_gc_json(&r).is_empty());
            }

            // Detached reflog orphan guard, non-durable base guard, shared-ref safety, and amended-branch safety
            let wt_det = root.join("wt-det");
            prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "--detach", &wt_det.to_string_lossy()]).is_ok());
            prop_assert!(fs::write(wt_det.join("det.txt"), "d").is_ok());
            prop_assert!(run_git(&wt_det, &["add", "det.txt"]).is_ok());
            prop_assert!(run_git(&wt_det, &["commit", "-q", "-m", "Add det"]).is_ok());
            let det_b = run_git(&wt_det, &["rev-parse", "HEAD"]).unwrap_or_default();
            prop_assert!(run_git(&wt_det, &["checkout", "-q", "--detach", &base]).is_ok());
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt_det, true, Some(&base), None, &base, true, OsStr::new("git")), WorktreeMergeStatus::Unmerged);
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt_det, true, Some(&det_b), None, &det_b, false, OsStr::new("git")), WorktreeMergeStatus::Unmerged);
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt_det, false, Some(&det_b), None, &det_b, false, OsStr::new("git")), WorktreeMergeStatus::Unmerged);
            prop_assert!(run_git(&main_repo, &["tag", "keep-det", &det_b]).is_ok());
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt_det, false, Some(&det_b), None, &det_b, false, OsStr::new("git")), WorktreeMergeStatus::MergedIntoBase);
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt_det, true, Some(&base), None, &base, true, OsStr::new("git")), WorktreeMergeStatus::MergedIntoBase);
            prop_assert!(run_git(&main_repo, &["merge", "-q", "--no-ff", &det_b, "-m", "Merge det"]).is_ok());
            let merged_det = run_git(&main_repo, &["rev-parse", "HEAD"]).unwrap_or(base.clone());
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt_det, true, Some(&det_b), None, &merged_det, true, OsStr::new("git")), WorktreeMergeStatus::MergedIntoBase);
            prop_assert!(run_git(&main_repo, &["worktree", "remove", &wt_miss.to_string_lossy()]).is_ok());
            if let Ok(r_no_miss) = audit_worktrees_with(&main_repo, &dry_cfg, OsStr::new("git"), None, &probe_wt2) {
                prop_assert!(!render_wt_gc_text(&r_no_miss).contains("missing merged worktree"));
            }

            prop_assert!(run_gc(&main_repo, &["--base".to_owned(), base.clone()]).is_ok());
            prop_assert!(run_gc_with(&main_repo, &["--base".to_owned(), base.clone(), "--json".to_owned()], OsStr::new("git"), None, &|| Ok(Vec::new())).is_ok());
            prop_assert!(run_gc_with(&main_repo, &["--bad".to_owned()], OsStr::new("git"), None, &|| Ok(Vec::new())).is_err());
            prop_assert!(run_gc_with(&main_repo, &["--base".to_owned(), "no-ref".to_owned()], OsStr::new("git"), None, &|| Ok(Vec::new())).is_err());

            let missing_git = OsStr::new("/nonexistent/git");
            let bad_ctx = AuditContext { git_program: missing_git, ..ctx };
            prop_assert!(remove_single_worktree_with(&bad_ctx, &wt0).is_err());
            prop_assert!(resolve_base_commit_with(&main_repo, "nope", OsStr::new("git")).is_err());
            prop_assert!(resolve_base_commit_with(&main_repo, "HEAD", missing_git).is_err());
            prop_assert!(list_worktrees_with(&root, OsStr::new("git")).is_err());
            prop_assert!(list_worktrees_with(&main_repo, missing_git).is_err());
            prop_assert_eq!(check_active_git_operations_with(&main_repo, missing_git), WorktreeCleanliness::StatusFailed);
            prop_assert_eq!(check_hidden_index_flags_with(&main_repo, missing_git), WorktreeCleanliness::StatusFailed);
            prop_assert_eq!(check_hidden_index_flags_with(&root, OsStr::new("git")), WorktreeCleanliness::StatusFailed);
            prop_assert_eq!(check_git_status_cleanliness_with(&main_repo, &wt0, missing_git), WorktreeCleanliness::StatusFailed);
            prop_assert_eq!(check_worktree_cleanliness_with(&main_repo, &root, OsStr::new("git")), WorktreeCleanliness::StatusFailed);
            prop_assert!(read_branch_reflog_oids_with(&main_repo, "b0", missing_git).is_empty());
            prop_assert!(read_branch_reflog_oids_with(&main_repo, "no-such-br", OsStr::new("git")).is_empty());
            prop_assert!(is_commit_reachable_from_shared_ref_with(&main_repo, &det_b, missing_git).is_err());
            prop_assert!(is_commit_reachable_from_shared_ref_with(&root, &det_b, OsStr::new("git")).is_err());
            prop_assert_eq!(verify_worktree_head_reflog_with(&main_repo, &wt0, &base, None, &base, true, missing_git), WorktreeMergeStatus::Unknown);
            prop_assert_eq!(verify_worktree_head_reflog_with(&main_repo, &root, &base, None, &base, true, OsStr::new("git")), WorktreeMergeStatus::Unknown);
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt0, true, None, None, &base, true, OsStr::new("git")), WorktreeMergeStatus::Unknown);
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt0, true, Some(&base), None, &base, true, missing_git), WorktreeMergeStatus::Unknown);
            prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt0, true, Some("deadbeefdeadbeef"), None, &base, true, OsStr::new("git")), WorktreeMergeStatus::Unknown);

            #[cfg(unix)]
            {
                let wt_rm = root.join("wt-rm");
                prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-rm", &wt_rm.to_string_lossy()]).is_ok());
                let b2 = commit_and_merge(&main_repo, &wt_rm, "b-rm", "rm2.txt").unwrap_or(base.clone());
                // Also test branch reflog retaining an amended commit
                let wt_am = root.join("wt-am");
                prop_assert!(run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-am", &wt_am.to_string_lossy()]).is_ok());
                prop_assert!(fs::write(wt_am.join("am.txt"), "1").is_ok());
                prop_assert!(run_git(&wt_am, &["add", "am.txt"]).is_ok());
                prop_assert!(run_git(&wt_am, &["commit", "-q", "-m", "Add am1"]).is_ok());
                let am_v1 = run_git(&wt_am, &["rev-parse", "HEAD"]).unwrap_or_default();
                prop_assert!(fs::write(wt_am.join("am.txt"), "2").is_ok());
                prop_assert!(run_git(&wt_am, &["add", "am.txt"]).is_ok());
                prop_assert!(run_git(&wt_am, &["commit", "-q", "--amend", "-m", "Add am2"]).is_ok());
                prop_assert!(run_git(&main_repo, &["merge", "-q", "--no-ff", "b-am", "-m", "Merge am"]).is_ok());
                let b3 = run_git(&main_repo, &["rev-parse", "HEAD"]).unwrap_or(b2.clone());
                let am_h = run_git(&wt_am, &["rev-parse", "HEAD"]).unwrap_or_default();
                prop_assert!(read_branch_reflog_oids_with(&main_repo, "b-am", OsStr::new("git")).contains(&am_v1));
                prop_assert_eq!(check_worktree_merged_with(&main_repo, &wt_am, true, Some(&am_h), Some("b-am"), &b3, true, OsStr::new("git")), WorktreeMergeStatus::MergedIntoBase);

                if let Ok(s) = write_stub(&root, "g-empty", "#!/bin/sh\nexit 0\n") {
                    prop_assert!(resolve_base_commit_with(&main_repo, "HEAD", s.as_os_str()).is_err());
                    prop_assert_eq!(check_active_git_operations_with(&main_repo, s.as_os_str()), WorktreeCleanliness::StatusFailed);
                }
                if let Ok(s) = write_stub(&root, "g-fail-list", "#!/bin/sh\ncase \"$*\" in *\"worktree list\"*) exit 1;; esac\nexec git \"$@\"\n") {
                    prop_assert!(audit_worktrees_with(&main_repo, &dry_cfg, s.as_os_str(), None, &|| Ok(Vec::new())).is_err());
                }
                if let Ok(s) = write_stub(&root, "g-fail-rl", "#!/bin/sh\ncase \"$*\" in *\"log -g\"*) exit 1;; esac\nexec git \"$@\"\n") {
                    let rl_ctx = AuditContext { git_program: s.as_os_str(), ..ctx };
                    let rl_e = WorktreeAuditEntry {
                        path: wt_rm.clone(),
                        head_sha: Some(run_git(&wt_rm, &["rev-parse", "HEAD"]).unwrap_or_default()),
                        branch: Some("b-rm".to_owned()),
                        disposition: WorktreeDisposition::RemovableMerged,
                        target_bytes: 0,
                    };
                    prop_assert_eq!(reverify_worktree_still_removable_with(&rl_ctx, &rl_e, None, &|| Ok(Vec::new())), Ok(false));
                }
                if let Ok(s) = write_stub(&root, "g-wrong-tip", "#!/bin/sh\ncase \"$*\" in *\"log -g\"*) printf '0000000000000000000000000000000000000000\\037commit: race\\0'; exit 0;; esac\nexec git \"$@\"\n") {
                    let wt_ctx = AuditContext { git_program: s.as_os_str(), ..ctx };
                    let wt_e = WorktreeAuditEntry {
                        path: wt_rm.clone(),
                        head_sha: Some(run_git(&wt_rm, &["rev-parse", "HEAD"]).unwrap_or_default()),
                        branch: Some("b-rm".to_owned()),
                        disposition: WorktreeDisposition::RemovableMerged,
                        target_bytes: 0,
                    };
                    prop_assert_eq!(reverify_worktree_still_removable_with(&wt_ctx, &wt_e, None, &|| Ok(Vec::new())), Ok(false));
                }
                if let Ok(s) = write_stub(&root, "g-empty-list", "#!/bin/sh\ncase \"$*\" in *\"worktree list\"*) exit 0;; esac\nexec git \"$@\"\n") {
                    prop_assert!(audit_worktrees_with(&main_repo, &dry_cfg, s.as_os_str(), None, &|| Ok(Vec::new())).is_err());
                }
                if let Ok(s) = write_stub(&root, "g-nonutf8", "#!/bin/sh\nprintf '\\377\\376'\n") {
                    prop_assert_eq!(check_active_git_operations_with(&main_repo, s.as_os_str()), WorktreeCleanliness::StatusFailed);
                    prop_assert!(read_branch_reflog_oids_with(&main_repo, "b-am", s.as_os_str()).is_empty());
                    prop_assert_eq!(verify_worktree_head_reflog_with(&main_repo, &wt_am, &am_h, None, &b3, true, s.as_os_str()), WorktreeMergeStatus::Unknown);
                }
                if let Ok(s) = write_stub(&root, "g-mb", "#!/bin/sh\ncase \"$*\" in *\"merge-base\"*) exit 2;; esac\nexec git \"$@\"\n") {
                    prop_assert_eq!(verify_worktree_head_reflog_with(&main_repo, &wt_det, &base, None, &base, true, s.as_os_str()), WorktreeMergeStatus::Unknown);
                }
                if let Ok(s) = write_stub(&root, "g-fer", "#!/bin/sh\ncase \"$*\" in *\"for-each-ref\"*) exit 1;; esac\nexec git \"$@\"\n") {
                    prop_assert_eq!(verify_worktree_head_reflog_with(&main_repo, &wt_det, &base, None, &base, true, s.as_os_str()), WorktreeMergeStatus::Unknown);
                }
                if let Ok(s) = write_stub(&root, "g-st", "#!/bin/sh\ncase \"$*\" in *\" status \"*) exit 1;; esac\nexec git \"$@\"\n") {
                    prop_assert_eq!(check_worktree_cleanliness_with(&main_repo, &wt_rm, s.as_os_str()), WorktreeCleanliness::StatusFailed);
                }
                if let Ok(s) = write_stub(&root, "g-rm", "#!/bin/sh\ncase \"$*\" in *\"worktree remove\"*) exit 1;; esac\nexec git \"$@\"\n") {
                    prop_assert!(run_gc_with(&main_repo, &["--base".to_owned(), b3.clone(), "--apply".to_owned()], s.as_os_str(), None, &|| Ok(Vec::new())).is_err());
                }
                let lc = root.join("lc");
                if let Ok(s) = write_stub(&root, "g-rv", &format!("#!/bin/sh\ncase \"$*\" in *\"worktree list\"*) if [ -f \"{}\" ]; then exit 1; fi; touch \"{}\";; esac\nexec git \"$@\"\n", lc.display(), lc.display())) {
                    prop_assert!(run_gc_with(&main_repo, &["--base".to_owned(), b3, "--apply".to_owned()], s.as_os_str(), None, &|| Ok(Vec::new())).is_err());
                }
            }
        }

        drop(fs::remove_dir_all(&root));
    }
}
