use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::{
    AuditContext, LiveProcessGuard, SeedOutcome, WorktreeAuditEntry, WorktreeCleanliness,
    WorktreeDisposition, WorktreeLockState, WorktreeMergeStatus, WorktreePresence, WorktreeRole,
    WtAddConfig, WtAddMode, WtGcConfig, audit_worktrees_with, check_active_git_operations_with,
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

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct WtTempDir {
    path: PathBuf,
}

impl WtTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("symbiote-wt-{label}-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!("failed to create `{}`: {err}", candidate.display()));
                }
            }
        }
        Err(format!("exhausted temp dir candidates for `{label}`"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create `{}`: {err}", parent.display()))?;
        }
        fs::write(&target, content)
            .map_err(|err| format!("failed to write `{}`: {err}", target.display()))
    }
}

impl Drop for WtTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|err| format!("failed to run git {args:?}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {args:?} failed: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn init_repo(dir: &Path) -> Result<String, String> {
    run_git(dir, &["init", "--quiet", "-b", "main"])?;
    run_git(dir, &["config", "user.email", "test@example.com"])?;
    run_git(dir, &["config", "user.name", "Test User"])?;
    fs::write(dir.join(".gitignore"), "target/\nxtask/target/\n.tools/\n.env\n.env.local\n*.log\n")
        .map_err(|err| format!("write .gitignore: {err}"))?;
    fs::write(dir.join("README.md"), "init\n").map_err(|err| format!("write README: {err}"))?;
    run_git(dir, &["add", ".gitignore", "README.md"])?;
    run_git(dir, &["commit", "--quiet", "-m", "Add init"])?;
    run_git(dir, &["rev-parse", "HEAD"])
}

fn commit_and_merge_branch(
    main_repo: &Path,
    wt: &Path,
    branch: &str,
    file: &str,
) -> Result<String, String> {
    fs::write(wt.join(file), format!("{branch}\n")).map_err(|e| format!("{e}"))?;
    run_git(wt, &["add", file])?;
    run_git(wt, &["commit", "--quiet", "-m", &format!("Add {file}")])?;
    run_git(main_repo, &["merge", "--quiet", "--no-ff", branch, "-m", &format!("Merge {branch}")])?;
    run_git(main_repo, &["rev-parse", "HEAD"])
}

#[cfg(unix)]
fn write_executable_stub(dir: &Path, name: &str, body: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt as _;

    let path = dir.join(name);
    fs::write(&path, body).map_err(|err| format!("write stub: {err}"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("chmod stub: {err}"))?;
    Ok(path)
}

#[test]
fn classifies_every_worktree_safety_guard_exhaustively() {
    let guards = [
        LiveProcessGuard::NoneFound,
        LiveProcessGuard::ActiveInWorktree,
        LiveProcessGuard::ProbeFailed,
    ];
    let cleans =
        [WorktreeCleanliness::Clean, WorktreeCleanliness::Dirty, WorktreeCleanliness::StatusFailed];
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
                for guard in guards {
                    for clean in cleans {
                        for merge in merges {
                            let disp = classify_worktree(role, lock, presence, guard, clean, merge);
                            let expected_removable = role == WorktreeRole::Linked
                                && lock == WorktreeLockState::Unlocked
                                && presence == WorktreePresence::PresentHealthy
                                && guard == LiveProcessGuard::NoneFound
                                && clean == WorktreeCleanliness::Clean
                                && merge == WorktreeMergeStatus::MergedIntoBase;
                            assert_eq!(disp.is_removable(), expected_removable);
                            assert_ne!(disp.wire_name(), "");
                            assert_ne!(disp.reason(), "");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn parses_wt_gc_arguments_and_rejects_invalid_flags() {
    assert_eq!(
        parse_wt_gc_args(&[]),
        Ok(WtGcConfig { base_rev: "origin/main".to_owned(), json: false, apply: false })
    );
    assert_eq!(
        parse_wt_gc_args(&[
            "--base".to_owned(),
            " main ".to_owned(),
            "--json".to_owned(),
            "--apply".to_owned(),
        ]),
        Ok(WtGcConfig { base_rev: "main".to_owned(), json: true, apply: true })
    );
    for bad in [
        vec!["--base".to_owned()],
        vec!["--base".to_owned(), "  ".to_owned()],
        vec!["--base".to_owned(), "-bad".to_owned()],
        vec!["--base".to_owned(), "a".to_owned(), "--base".to_owned(), "b".to_owned()],
        vec!["--unknown".to_owned()],
    ] {
        assert!(parse_wt_gc_args(&bad).is_err(), "expected wt-gc error for {bad:?}");
    }
}

#[test]
fn parses_wt_add_arguments_and_rejects_invalid_flags() {
    assert_eq!(
        parse_wt_add_args(&[
            "/tmp/wt1".to_owned(),
            "--branch".to_owned(),
            "dkubb/add/demo".to_owned(),
            "--base".to_owned(),
            "origin/main".to_owned(),
            "--from".to_owned(),
            "/tmp/src".to_owned(),
        ]),
        Ok(WtAddConfig {
            dest_path: PathBuf::from("/tmp/wt1"),
            mode: WtAddMode::NewBranch {
                branch: "dkubb/add/demo".to_owned(),
                base: Some("origin/main".to_owned()),
            },
            seed_from: Some(PathBuf::from("/tmp/src")),
            no_seed: false,
        })
    );
    assert_eq!(
        parse_wt_add_args(&[
            "/tmp/wt2".to_owned(),
            "--existing".to_owned(),
            "feat".to_owned(),
            "--no-seed".to_owned(),
        ]),
        Ok(WtAddConfig {
            dest_path: PathBuf::from("/tmp/wt2"),
            mode: WtAddMode::ExistingBranch { branch: "feat".to_owned() },
            seed_from: None,
            no_seed: true,
        })
    );
    assert_eq!(
        parse_wt_add_args(&["/tmp/wt3".to_owned(), "--detach".to_owned()]),
        Ok(WtAddConfig {
            dest_path: PathBuf::from("/tmp/wt3"),
            mode: WtAddMode::Detach { base: None },
            seed_from: None,
            no_seed: false,
        })
    );
    for bad in [
        vec![],
        vec!["--branch".to_owned()],
        vec!["--branch".to_owned(), "-bad".to_owned()],
        vec!["/tmp/wt".to_owned(), "--existing".to_owned()],
        vec!["/tmp/wt".to_owned(), "--detach".to_owned(), "--base".to_owned()],
        vec!["/tmp/wt".to_owned(), "--detach".to_owned(), "--from".to_owned()],
        vec!["/tmp/wt".to_owned()],
        vec!["/tmp/wt".to_owned(), "--branch".to_owned(), "a".to_owned(), "--detach".to_owned()],
        vec![
            "/tmp/wt".to_owned(),
            "--branch".to_owned(),
            "a".to_owned(),
            "--branch".to_owned(),
            "b".to_owned(),
        ],
        vec![
            "/tmp/wt".to_owned(),
            "--existing".to_owned(),
            "a".to_owned(),
            "--existing".to_owned(),
            "b".to_owned(),
        ],
        vec![
            "/tmp/wt".to_owned(),
            "--existing".to_owned(),
            "a".to_owned(),
            "--base".to_owned(),
            "main".to_owned(),
        ],
        vec![
            "/tmp/wt".to_owned(),
            "--detach".to_owned(),
            "--base".to_owned(),
            "a".to_owned(),
            "--base".to_owned(),
            "b".to_owned(),
        ],
        vec![
            "/tmp/wt".to_owned(),
            "--detach".to_owned(),
            "--from".to_owned(),
            "a".to_owned(),
            "--from".to_owned(),
            "b".to_owned(),
        ],
        vec!["/tmp/wt".to_owned(), "--detach".to_owned(), "--bad-flag".to_owned()],
        vec!["/tmp/wt".to_owned(), "extra".to_owned(), "--detach".to_owned()],
        vec!["   ".to_owned(), "--detach".to_owned()],
    ] {
        assert!(parse_wt_add_args(&bad).is_err(), "expected wt-add error for {bad:?}");
    }
}

#[test]
fn parses_porcelain_worktrees_process_probes_sizes_and_format_bytes() -> Result<(), String> {
    let raw = b"worktree /repo\0HEAD 11111111\0branch refs/heads/main\0\0\
worktree /wt-a\0HEAD 22222222\0detached\0locked reason\0\0\
worktree /wt-b\0bare\0prunable gone\0\0\
worktree /wt-c\0HEAD 33333333\0branch custom/ref\0locked\0prunable\0";
    let parsed = parse_worktree_list_porcelain_z(raw)?;
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[0].branch.as_deref(), Some("main"));
    assert!(parsed[1].is_locked);
    assert!(parsed[2].is_prunable);
    assert_eq!(parsed[3].branch.as_deref(), Some("custom/ref"));
    assert!(parse_worktree_list_porcelain_z(&[0xff, 0xfe]).is_err());
    assert!(parse_worktree_list_porcelain_z(b"HEAD 1111\0").is_err());

    assert_eq!(
        parse_lsof_cwd_output(b"p100\nfcwd\nn/tmp/wt-a\r\np200\nn\nn/tmp/wt-\\xc3\\xA9\\\\dir\n"),
        Ok(vec![PathBuf::from("/tmp/wt-a"), PathBuf::from("/tmp/wt-é\\dir")])
    );
    assert!(parse_lsof_cwd_output(b"n/tmp/bad-\\xzz\n").is_err());
    assert!(parse_lsof_cwd_output(b"n/tmp/bad-\\x\n").is_err());
    assert!(parse_lsof_cwd_output(b"n/tmp/bad-\\x0\n").is_err());
    assert!(parse_lsof_cwd_output(b"n/tmp/bad-\\n\n").is_err());
    assert!(parse_lsof_cwd_output(b"n/tmp/bad-\\x0z\n").is_err());

    let oid_a = "a".repeat(40);
    let oid_b = "b".repeat(40);
    let valid_reflog = format!("{oid_a}\x1fcommit: Add foo\0{oid_b}\x1freset: moving to HEAD\0");
    assert_eq!(parse_head_reflog_z(valid_reflog.as_bytes()).map(|v| v.len()), Ok(2));
    assert!(parse_head_reflog_z(&[0xff, 0xfe]).is_err());
    assert!(parse_head_reflog_z(b"").is_err());
    assert!(parse_head_reflog_z(b"no-separator\0").is_err());
    assert!(parse_head_reflog_z(b"gpg: Signature made\x1fcommit: x\0").is_err());
    assert!(is_work_creating_reflog_subject("commit: Add feature"));
    assert!(is_work_creating_reflog_subject("commit (amend): Fix typo"));
    assert!(is_work_creating_reflog_subject("merge topic: Merge made by the 'ort' strategy."));
    assert!(!is_work_creating_reflog_subject("merge origin/main: Fast-forward"));
    assert!(!is_work_creating_reflog_subject("cherry-pick: fast-forward"));
    assert!(!is_work_creating_reflog_subject("reset: moving to HEAD"));
    assert!(!is_work_creating_reflog_subject(""));
    assert_eq!(shell_quote_single("/tmp/a'b c"), "'/tmp/a'\\''b c'");
    assert_eq!(
        resolve_path_against_cwd(None, Path::new("/repo"), Path::new("rel")),
        PathBuf::from("/repo/rel")
    );
    assert_eq!(
        resolve_path_against_cwd(
            Some(Path::new("/repo/xtask")),
            Path::new("/repo"),
            Path::new("../wt")
        ),
        PathBuf::from("/repo/xtask/../wt")
    );
    Ok(())
}

#[test]
fn probes_live_processes_and_measures_directory_sizes() -> Result<(), String> {
    let proc_dir = WtTempDir::new("fake-proc")?;
    fs::create_dir_all(proc_dir.path.join("1234")).map_err(|e| format!("{e}"))?;
    fs::create_dir_all(proc_dir.path.join("5678")).map_err(|e| format!("{e}"))?;
    fs::create_dir_all(proc_dir.path.join("self")).map_err(|e| format!("{e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        std::os::unix::fs::symlink(&proc_dir.path, proc_dir.path.join("1234/cwd"))
            .map_err(|e| format!("{e}"))?;
        let cwds = collect_proc_cwd_paths_in(&proc_dir.path)?;
        assert_eq!(cwds, vec![proc_dir.path.clone()]);

        fs::write(proc_dir.path.join("5678/cwd"), "not-a-symlink").map_err(|e| format!("{e}"))?;
        assert!(collect_proc_cwd_paths_in(&proc_dir.path).is_err());
        fs::remove_file(proc_dir.path.join("5678/cwd")).map_err(|e| format!("{e}"))?;

        let p_dir = proc_dir.path.join("7777");
        fs::create_dir_all(&p_dir).map_err(|e| format!("{e}"))?;
        std::os::unix::fs::symlink(&proc_dir.path, p_dir.join("cwd"))
            .map_err(|e| format!("{e}"))?;
        fs::set_permissions(&p_dir, fs::Permissions::from_mode(0o000))
            .map_err(|e| format!("{e}"))?;
        // Unreadable PID (e.g. root daemon or non-dumpable `(sd-pam)`/`ssh-agent`) is skipped
        // while readable PIDs still succeed.
        let skipped_res = collect_proc_cwd_paths_in(&proc_dir.path);
        fs::set_permissions(&p_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{e}"))?;
        assert_eq!(skipped_res?, vec![proc_dir.path.clone()]);

        // Empty or all-unreadable proc root fails closed.
        let empty_proc = WtTempDir::new("empty-proc")?;
        assert!(collect_proc_cwd_paths_in(&empty_proc.path).is_err());
    }
    assert!(collect_proc_cwd_paths_in(&proc_dir.path.join("missing")).is_err());

    let os_cwds = probe_live_process_cwds_os()?;
    assert_ne!(os_cwds, Vec::<PathBuf>::new());
    #[cfg(target_os = "macos")]
    {
        assert!(
            super::probe_live_process_cwds_macos_with(OsStr::new("/nonexistent/lsof")).is_err()
        );
        assert!(super::probe_live_process_cwds_macos_with(OsStr::new("false")).is_err());
    }

    let combined = collect_canonical_live_cwds(
        Some(&proc_dir.path),
        Some(&proc_dir.path),
        &|| Ok(Vec::new()),
    )?;
    assert!(worktree_has_live_process(&proc_dir.path, &combined));
    assert!(!worktree_has_live_process(&proc_dir.path.join("sibling"), &combined));
    assert!(collect_canonical_live_cwds(None, None, &|| Ok(Vec::new())).is_ok());
    assert!(collect_canonical_live_cwds(None, None, &|| Err("boom".to_owned())).is_err());
    assert!(post_probe_state_unchanged(Some("a"), Some("a"), b"r", Some(b"r"), true, true, true));
    assert!(!post_probe_state_unchanged(Some("a"), Some("b"), b"r", Some(b"r"), true, true, true));
    assert!(!post_probe_state_unchanged(Some("a"), Some("a"), b"r", Some(b"x"), true, true, true));
    assert!(!post_probe_state_unchanged(Some("a"), Some("a"), b"r", Some(b"r"), true, false, true));
    assert!(!post_probe_state_unchanged(Some("a"), Some("a"), b"r", Some(b"r"), true, true, false));

    let size_dir = WtTempDir::new("size")?;
    assert_eq!(dir_size_bytes(&size_dir.path.join("missing")), 0);
    size_dir.write("single.bin", "12345")?;
    assert_eq!(dir_size_bytes(&size_dir.path.join("single.bin")), 5);
    size_dir.write("nested/a.bin", "1234567890")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        std::os::unix::fs::symlink(
            size_dir.path.join("single.bin"),
            size_dir.path.join("nested/link"),
        )
        .map_err(|e| format!("{e}"))?;
        assert_eq!(dir_size_bytes(&size_dir.path.join("nested/link")), 0);
        let unreadable = size_dir.path.join("nested/unreadable");
        fs::create_dir(&unreadable).map_err(|e| format!("{e}"))?;
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))
            .map_err(|e| format!("{e}"))?;
        assert_eq!(dir_size_bytes(&size_dir.path.join("nested")), 10);
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{e}"))?;
    }
    assert_eq!(format_bytes(512), "512 B");
    assert_eq!(format_bytes(2048), "2.0 KiB");
    assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MiB");
    assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.0 GiB");
    Ok(())
}

#[test]
fn checks_ignored_env_diff_and_untracked_overrides() -> Result<(), String> {
    let root = WtTempDir::new("cleanliness-env")?;
    let primary = root.path.join("primary");
    let wt = root.path.join("wt");
    fs::create_dir_all(&primary).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&primary)?;
    fs::write(primary.join(".env"), "KEY=1\n").map_err(|e| format!("{e}"))?;
    fs::write(primary.join(".env.local"), "LOC=1\n").map_err(|e| format!("{e}"))?;
    run_git(&primary, &["worktree", "add", "-q", "-b", "br", &wt.to_string_lossy()])?;

    fs::write(wt.join(".env"), "KEY=1\n").map_err(|e| format!("{e}"))?;
    fs::write(wt.join(".env.local"), "LOC=1\n").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(wt.join("target/debug")).map_err(|e| format!("{e}"))?;
    fs::write(wt.join("target/debug/bin"), "ok").map_err(|e| format!("{e}"))?;
    for path in [
        "target",
        "xtask/target",
        ".tools",
        "target/a",
        "xtask/target/a",
        ".tools/a",
        ".env",
        ".env.local",
    ] {
        assert!(is_reproducible_ignored_path(path, &primary, &wt), "expected reproducible: {path}");
    }
    assert!(!is_reproducible_ignored_path("notes.log", &primary, &wt));
    assert_eq!(
        check_worktree_cleanliness_with(&primary, &wt, OsStr::new("git")),
        WorktreeCleanliness::Clean
    );
    Ok(())
}

#[test]
fn blocks_nested_repos_bare_repos_unreadable_dirs_and_untracked_overrides() -> Result<(), String> {
    let root = WtTempDir::new("cleanliness-nested")?;
    let primary = root.path.join("primary");
    let wt = root.path.join("wt");
    fs::create_dir_all(&primary).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&primary)?;
    fs::write(primary.join(".env"), "KEY=1\n").map_err(|e| format!("{e}"))?;
    run_git(&primary, &["worktree", "add", "-q", "-b", "br", &wt.to_string_lossy()])?;
    fs::write(wt.join(".env"), "KEY=1\n").map_err(|e| format!("{e}"))?;

    // Independent nested git repo AND bare git repo inside `.tools/` block removal even though `.tools/` is ignored.
    let nested_tool_repo = wt.join(".tools/local-tool");
    fs::create_dir_all(&nested_tool_repo).map_err(|e| format!("{e}"))?;
    let _nested_sha = init_repo(&nested_tool_repo)?;
    assert!(dir_contains_git_marker(&wt.join(".tools")));
    assert!(!is_reproducible_ignored_path(".tools/", &primary, &wt));
    assert_eq!(
        check_worktree_cleanliness_with(&primary, &wt, OsStr::new("git")),
        WorktreeCleanliness::Dirty
    );
    fs::remove_dir_all(wt.join(".tools")).map_err(|e| format!("{e}"))?;
    let bare_tool_repo = wt.join(".tools/local.git");
    fs::create_dir_all(&bare_tool_repo).map_err(|e| format!("{e}"))?;
    run_git(&bare_tool_repo, &["init", "--quiet", "--bare", "-b", "main"])?;
    assert!(dir_contains_git_marker(&wt.join(".tools")));
    assert!(!is_reproducible_ignored_path(".tools/", &primary, &wt));
    // Bare repository with symlink `HEAD` (`core.preferSymlinkRefs`) is also detected.
    #[cfg(unix)]
    {
        fs::remove_file(bare_tool_repo.join("HEAD")).map_err(|e| format!("{e}"))?;
        std::os::unix::fs::symlink("refs/heads/main", bare_tool_repo.join("HEAD"))
            .map_err(|e| format!("{e}"))?;
        assert!(dir_contains_git_marker(&wt.join(".tools")));
    }
    // Directory iteration error (`EIO`) fails closed immediately.
    let mut eio_iter = std::iter::once(Err(std::io::Error::other("EIO")));
    assert!(inspect_dir_entries_for_git_marker(&mut eio_iter, &mut Vec::new()));
    // Partial bare markers (HEAD alone, or HEAD + objects without refs) do not trigger false positives.
    let head_only = wt.join(".tools/head-only");
    fs::create_dir_all(&head_only).map_err(|e| format!("{e}"))?;
    fs::write(head_only.join("HEAD"), "ref: refs/heads/main\n").map_err(|e| format!("{e}"))?;
    assert!(!dir_contains_git_marker(&head_only));
    fs::create_dir_all(head_only.join("objects")).map_err(|e| format!("{e}"))?;
    assert!(!dir_contains_git_marker(&head_only));
    fs::remove_dir_all(wt.join(".tools")).map_err(|e| format!("{e}"))?;
    assert!(env_files_match_primary_if_present(&primary, &wt));
    fs::write(wt.join(".env"), "MUTATED=1\n").map_err(|e| format!("{e}"))?;
    assert!(!env_files_match_primary_if_present(&primary, &wt));
    fs::write(wt.join(".env"), "KEY=1\n").map_err(|e| format!("{e}"))?;
    assert!(!dir_contains_git_marker(&wt.join(".env")));
    assert!(!dir_contains_git_marker(&wt.join("no-such-dir")));
    assert!(dir_contains_git_marker(&wt.join(".env/not-a-dir")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let unr_tools = wt.join(".tools/unreadable");
        fs::create_dir_all(&unr_tools).map_err(|e| format!("{e}"))?;
        fs::set_permissions(&unr_tools, fs::Permissions::from_mode(0o000))
            .map_err(|e| format!("{e}"))?;
        assert!(dir_contains_git_marker(&wt.join(".tools")));
        fs::set_permissions(&unr_tools, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{e}"))?;
        // Mode 0444 dir (readable but not searchable) fails closed when `symlink_metadata` on child errors.
        let ro_search = wt.join(".tools/ro-nosearch");
        fs::create_dir_all(ro_search.join("clone")).map_err(|e| format!("{e}"))?;
        fs::set_permissions(&ro_search, fs::Permissions::from_mode(0o444))
            .map_err(|e| format!("{e}"))?;
        assert!(dir_contains_git_marker(&wt.join(".tools")));
        fs::set_permissions(&ro_search, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{e}"))?;
        fs::remove_dir_all(wt.join(".tools")).map_err(|e| format!("{e}"))?;
    }

    // Untracked file caught even with `status.showUntrackedFiles=no`.
    run_git(&wt, &["config", "status.showUntrackedFiles", "no"])?;
    fs::write(wt.join("untracked.rs"), "fn f() {}\n").map_err(|e| format!("{e}"))?;
    assert_eq!(
        check_worktree_cleanliness_with(&primary, &wt, OsStr::new("git")),
        WorktreeCleanliness::Dirty
    );
    fs::remove_file(wt.join("untracked.rs")).map_err(|e| format!("{e}"))?;

    // Same-length, different-length, and unreadable `.env` all block removal.
    fs::write(wt.join(".env"), "KEY=2\n").map_err(|e| format!("{e}"))?;
    assert_eq!(
        check_worktree_cleanliness_with(&primary, &wt, OsStr::new("git")),
        WorktreeCleanliness::Dirty
    );
    fs::write(wt.join(".env"), "KEY=LONG\n").map_err(|e| format!("{e}"))?;
    assert!(!regular_files_have_identical_bytes(&primary.join(".env"), &wt.join(".env")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        fs::write(wt.join(".env"), "KEY=1\n").map_err(|e| format!("{e}"))?;
        fs::set_permissions(wt.join(".env"), fs::Permissions::from_mode(0o000))
            .map_err(|e| format!("{e}"))?;
        assert!(!regular_files_have_identical_bytes(&primary.join(".env"), &wt.join(".env")));
        fs::set_permissions(wt.join(".env"), fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("{e}"))?;
    }
    assert!(!regular_files_have_identical_bytes(&primary.join("missing"), &wt.join(".env")));
    assert!(!regular_files_have_identical_bytes(&primary.join(".env"), &wt.join("missing")));
    assert!(!regular_files_have_identical_bytes(&primary, &wt));
    assert!(!regular_files_have_identical_bytes(&primary.join(".env"), &wt));
    // Non-`NotFound` error (`ENOTDIR` on `file/child`) fails closed as existing.
    assert!(worktree_path_exists(&primary.join(".env/child")));
    // Primary repo returns relative `.git/...` paths from `git rev-parse --git-path`.
    assert_eq!(
        check_active_git_operations_with(&primary, OsStr::new("git")),
        WorktreeCleanliness::Clean
    );
    Ok(())
}

#[test]
fn checks_active_git_ops_index_flags_and_status_parsing() -> Result<(), String> {
    let root = WtTempDir::new("cleanliness-ops")?;
    let primary = root.path.join("primary");
    let wt = root.path.join("wt");
    fs::create_dir_all(&primary).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&primary)?;
    fs::write(primary.join(".env"), "KEY=1\n").map_err(|e| format!("{e}"))?;
    run_git(&primary, &["worktree", "add", "-q", "-b", "br", &wt.to_string_lossy()])?;
    fs::write(wt.join(".env"), "KEY=1\n").map_err(|e| format!("{e}"))?;

    // Hidden `--assume-unchanged` and `--skip-worktree` index flags block removal.
    run_git(&wt, &["update-index", "--assume-unchanged", "README.md"])?;
    assert_eq!(
        check_worktree_cleanliness_with(&primary, &wt, OsStr::new("git")),
        WorktreeCleanliness::Dirty
    );
    run_git(&wt, &["update-index", "--no-assume-unchanged", "README.md"])?;
    run_git(&wt, &["update-index", "--skip-worktree", "README.md"])?;
    assert_eq!(
        check_worktree_cleanliness_with(&primary, &wt, OsStr::new("git")),
        WorktreeCleanliness::Dirty
    );
    run_git(&wt, &["update-index", "--no-skip-worktree", "README.md"])?;
    assert_eq!(
        classify_ls_files_v_z(b"S absent-sparse.rs\0H README.md\0", &wt),
        WorktreeCleanliness::Clean
    );
    assert_eq!(classify_ls_files_v_z(&[0xff, 0xfe], &wt), WorktreeCleanliness::StatusFailed);
    assert_eq!(classify_ls_files_v_z(b"malformed\0", &wt), WorktreeCleanliness::StatusFailed);
    assert_eq!(classify_ls_files_v_z(b" empty-tag\0", &wt), WorktreeCleanliness::StatusFailed);
    assert_eq!(
        check_hidden_index_flags_with(&wt, OsStr::new("/nonexistent/git")),
        WorktreeCleanliness::StatusFailed
    );
    assert_eq!(
        check_hidden_index_flags_with(&root.path, OsStr::new("git")),
        WorktreeCleanliness::StatusFailed
    );
    assert_eq!(
        check_git_status_cleanliness_with(&primary, &wt, OsStr::new("/nonexistent/git")),
        WorktreeCleanliness::StatusFailed
    );

    // Active rebase-merge marker blocks removal even with empty status.
    let rebase_dir = run_git(&wt, &["rev-parse", "--git-path", "rebase-merge"])?;
    let rebase_path = if Path::new(&rebase_dir).is_absolute() {
        PathBuf::from(rebase_dir)
    } else {
        wt.join(rebase_dir)
    };
    fs::create_dir_all(&rebase_path).map_err(|e| format!("{e}"))?;
    assert_eq!(
        check_worktree_cleanliness_with(&primary, &wt, OsStr::new("git")),
        WorktreeCleanliness::Dirty
    );
    fs::remove_dir_all(&rebase_path).map_err(|e| format!("{e}"))?;

    assert_eq!(
        classify_git_status_porcelain_z(&[0xff, 0xfe], &primary, &wt),
        WorktreeCleanliness::StatusFailed
    );
    assert_eq!(
        classify_git_status_porcelain_z(b" M README.md\0", &primary, &wt),
        WorktreeCleanliness::Dirty
    );
    assert_eq!(
        classify_git_status_porcelain_z(b"!! target/\0!! .env\0", &primary, &wt),
        WorktreeCleanliness::Clean
    );
    Ok(())
}

#[test]
fn audits_and_applies_wt_gc_respecting_all_safety_guards_on_real_repo() -> Result<(), String> {
    let root = WtTempDir::new("gc-real")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _init_sha = init_repo(&main_repo)?;

    let wt_merged = root.path.join("wt-merged");
    let wt_unstarted = root.path.join("wt-unstarted");
    let wt_outer = root.path.join("wt-outer");
    let wt_live = root.path.join("wt-live");
    let wt_dirty = root.path.join("wt-dirty");
    let wt_locked = root.path.join("wt-locked");
    let wt_unmerged = root.path.join("wt-unmerged");
    let wt_prunable_present = root.path.join("wt-prunable-present");
    let wt_missing_merged = root.path.join("wt-missing-merged");

    for (wt, branch) in [
        (&wt_merged, "merged-clean"),
        (&wt_outer, "merged-outer"),
        (&wt_live, "merged-live"),
        (&wt_dirty, "merged-dirty"),
        (&wt_locked, "merged-locked"),
        (&wt_unmerged, "unmerged-feat"),
        (&wt_prunable_present, "prunable-present"),
        (&wt_missing_merged, "missing-merged"),
    ] {
        run_git(&main_repo, &["worktree", "add", "-q", "-b", branch, &wt.to_string_lossy()])?;
    }

    // Commit and merge `wt_merged`, `wt_outer`, `wt_live`, `wt_dirty`, `wt_missing_merged` so they have real history.
    drop(commit_and_merge_branch(&main_repo, &wt_merged, "merged-clean", "m1.txt")?);
    drop(commit_and_merge_branch(&main_repo, &wt_outer, "merged-outer", "m2.txt")?);
    drop(commit_and_merge_branch(&main_repo, &wt_live, "merged-live", "m3.txt")?);
    drop(commit_and_merge_branch(&main_repo, &wt_dirty, "merged-dirty", "m4.txt")?);
    let base_sha =
        commit_and_merge_branch(&main_repo, &wt_missing_merged, "missing-merged", "m5.txt")?;

    // Brand-new unstarted worktree at `base_sha` MUST NOT be removable!
    run_git(
        &main_repo,
        &["worktree", "add", "-q", "-b", "brand-new", &wt_unstarted.to_string_lossy()],
    )?;
    // Nested worktree inside `wt_outer/target/inner` MUST protect `wt_outer`!
    let wt_inner = wt_outer.join("target/inner");
    run_git(
        &main_repo,
        &["worktree", "add", "-q", "-b", "nested-inner", &wt_inner.to_string_lossy()],
    )?;
    assert!(worktree_contains_nested_worktree(
        &wt_outer,
        &[super::canonical_or_original(&wt_inner)]
    ));

    fs::create_dir_all(wt_merged.join("target/debug")).map_err(|e| format!("{e}"))?;
    fs::write(wt_merged.join("target/debug/bin"), "0123456789").map_err(|e| format!("{e}"))?;
    fs::write(wt_dirty.join("dirty.txt"), "untracked\n").map_err(|e| format!("{e}"))?;
    run_git(&main_repo, &["worktree", "lock", &wt_locked.to_string_lossy()])?;
    fs::write(wt_unmerged.join("feat.txt"), "ahead\n").map_err(|e| format!("{e}"))?;
    run_git(&wt_unmerged, &["add", "feat.txt"])?;
    run_git(&wt_unmerged, &["commit", "--quiet", "-m", "Add unmerged"])?;
    fs::remove_file(wt_prunable_present.join(".git")).map_err(|e| format!("{e}"))?;
    fs::remove_dir_all(&wt_missing_merged).map_err(|e| format!("{e}"))?;

    let live_subdir = wt_live.join("sub");
    fs::create_dir(&live_subdir).map_err(|e| format!("{e}"))?;
    let probe_live = || Ok(vec![live_subdir.clone()]);

    let dry_cfg = WtGcConfig { base_rev: base_sha.clone(), json: false, apply: false };
    let dry = audit_worktrees_with(&main_repo, &dry_cfg, OsStr::new("git"), None, &probe_live)?;
    assert_eq!(dry.removable_count, 1);
    assert_eq!(dry.prunable_missing_count, 1);
    assert!(dry.entries.iter().any(|e| {
        e.path.ends_with("wt-unstarted") && e.disposition == WorktreeDisposition::ActiveUnstarted
    }));
    assert!(dry.entries.iter().any(|e| {
        e.path.ends_with("wt-outer") && e.disposition == WorktreeDisposition::UnsafeNestedWorktree
    }));
    assert!(render_wt_gc_text(&dry).contains("git worktree remove "));
    assert!(!render_wt_gc_text(&dry).contains("git worktree prune"));
    let parsed_json: serde_json::Value =
        serde_json::from_str(&render_wt_gc_json(&dry)).map_err(|e| format!("json: {e}"))?;
    assert_eq!(parsed_json["removable_count"], 1);

    let probe_fail = audit_worktrees_with(&main_repo, &dry_cfg, OsStr::new("git"), None, &|| {
        Err("probe unavailable".to_owned())
    })?;
    assert!(render_wt_gc_text(&probe_fail).contains("live-process probe failed"));

    let apply_cfg = WtGcConfig { base_rev: base_sha.clone(), json: false, apply: true };
    let applied =
        audit_worktrees_with(&main_repo, &apply_cfg, OsStr::new("git"), None, &probe_live)?;
    assert_eq!(applied.removed_paths.len(), 1);
    assert!(render_wt_gc_json(&applied).contains("wt-merged"));
    assert!(!wt_merged.exists());
    assert!(wt_unstarted.is_dir() && wt_outer.is_dir() && wt_inner.is_dir());
    assert!(wt_live.is_dir() && wt_dirty.is_dir() && wt_locked.is_dir() && wt_unmerged.is_dir());
    assert!(wt_prunable_present.is_dir());

    // After removing the missing worktree individually, text output omits the missing hint.
    run_git(&main_repo, &["worktree", "remove", &wt_missing_merged.to_string_lossy()])?;
    let no_missing =
        audit_worktrees_with(&main_repo, &dry_cfg, OsStr::new("git"), None, &probe_live)?;
    assert_eq!(no_missing.prunable_missing_count, 0);
    assert!(!render_wt_gc_text(&no_missing).contains("missing merged worktree"));

    assert_eq!(run_gc(&main_repo, &["--base".to_owned(), base_sha.clone()]), Ok(()));
    let json_args = ["--base".to_owned(), base_sha, "--json".to_owned()];
    assert_eq!(
        run_gc_with(&main_repo, &json_args, OsStr::new("git"), None, &|| Ok(vec![])),
        Ok(())
    );
    Ok(())
}

#[test]
fn fails_closed_on_invalid_run_gc_arguments_and_unknown_base_ref() -> Result<(), String> {
    let root = WtTempDir::new("gc-run-errs")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _init = init_repo(&main_repo)?;
    assert!(
        run_gc_with(&main_repo, &["--unknown".to_owned()], OsStr::new("git"), None, &|| Ok(
            Vec::new()
        ))
        .is_err()
    );
    assert!(
        run_gc_with(
            &main_repo,
            &["--base".to_owned(), "no-such-ref".to_owned()],
            OsStr::new("git"),
            None,
            &|| Ok(Vec::new()),
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn protects_unmerged_detached_reflog_commits_and_fast_forwarded_unstarted_worktrees()
-> Result<(), String> {
    let root = WtTempDir::new("gc-reflog-guards")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let m0 = init_repo(&main_repo)?;

    // S1: detached-HEAD worktree commits `B` then checks out `m0` -> `B` MUST NOT be orphaned!
    let wt_detached = root.path.join("wt-detached");
    run_git(&main_repo, &["worktree", "add", "-q", "--detach", &wt_detached.to_string_lossy()])?;
    fs::write(wt_detached.join("secret.txt"), "unmerged\n").map_err(|e| format!("{e}"))?;
    run_git(&wt_detached, &["add", "secret.txt"])?;
    run_git(&wt_detached, &["commit", "--quiet", "-m", "Add unmerged detached commit"])?;
    let b_sha = run_git(&wt_detached, &["rev-parse", "HEAD"])?;
    run_git(&wt_detached, &["checkout", "--quiet", "--detach", &m0])?;
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_detached,
            true,
            Some(&m0),
            None,
            &m0,
            true,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::Unmerged
    );
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_detached,
            true,
            Some(&b_sha),
            None,
            &b_sha,
            false,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::Unmerged
    );
    // Missing worktree with non-durable base (`base_is_durable = false`) and unreferenced commit stays Unmerged.
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_detached,
            false,
            Some(&b_sha),
            None,
            &b_sha,
            false,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::Unmerged
    );
    run_git(&main_repo, &["tag", "saved-b", &b_sha])?;
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_detached,
            false,
            Some(&b_sha),
            None,
            &b_sha,
            false,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::MergedIntoBase
    );
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_detached,
            true,
            Some(&m0),
            None,
            &m0,
            true,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::MergedIntoBase
    );
    // Detached commit merged into main hits ancestor-of-durable-base continuation for prior reflog OID `m0`.
    run_git(&main_repo, &["merge", "--quiet", "--no-ff", &b_sha, "-m", "Merge detached b"])?;
    let merged_b = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_detached,
            true,
            Some(&b_sha),
            None,
            &merged_b,
            true,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::MergedIntoBase
    );
    Ok(())
}

#[test]
fn keeps_fast_forwarded_unstarted_worktree_unstarted() -> Result<(), String> {
    let root = WtTempDir::new("gc-ff-unstarted")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _m0 = init_repo(&main_repo)?;
    let wt_ff = root.path.join("wt-ff");
    run_git(
        &main_repo,
        &["worktree", "add", "-q", "-b", "ff-unstarted", &wt_ff.to_string_lossy()],
    )?;
    fs::write(main_repo.join("m1.txt"), "m1\n").map_err(|e| format!("{e}"))?;
    run_git(&main_repo, &["add", "m1.txt"])?;
    run_git(&main_repo, &["commit", "--quiet", "-m", "Add m1"])?;
    let m1 = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    run_git(&wt_ff, &["merge", "--quiet", "--ff-only", &m1])?;
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_ff,
            true,
            Some(&m1),
            Some("ff-unstarted"),
            &m1,
            true,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::Unstarted
    );
    Ok(())
}

#[test]
fn retains_amended_branch_commits_via_common_branch_reflog() -> Result<(), String> {
    let root = WtTempDir::new("gc-amended-reflog")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _m0 = init_repo(&main_repo)?;
    let wt_amend = root.path.join("wt-amend");
    run_git(
        &main_repo,
        &["worktree", "add", "-q", "-b", "amended-br", &wt_amend.to_string_lossy()],
    )?;
    fs::write(wt_amend.join("a.txt"), "v1\n").map_err(|e| format!("{e}"))?;
    run_git(&wt_amend, &["add", "a.txt"])?;
    run_git(&wt_amend, &["commit", "--quiet", "-m", "Add a v1"])?;
    let v1_sha = run_git(&wt_amend, &["rev-parse", "HEAD"])?;
    fs::write(wt_amend.join("a.txt"), "v2\n").map_err(|e| format!("{e}"))?;
    run_git(&wt_amend, &["add", "a.txt"])?;
    run_git(&wt_amend, &["commit", "--quiet", "--amend", "-m", "Add a v2"])?;
    run_git(&main_repo, &["merge", "--quiet", "--no-ff", "amended-br", "-m", "Merge amended"])?;
    let m2 = run_git(&main_repo, &["rev-parse", "HEAD"])?;
    let amend_head = run_git(&wt_amend, &["rev-parse", "HEAD"])?;
    let branch_oids = read_branch_reflog_oids_with(&main_repo, "amended-br", OsStr::new("git"));
    assert!(branch_oids.contains(&v1_sha), "branch reflog must retain amended-away commit OID");
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_amend,
            true,
            Some(&amend_head),
            Some("amended-br"),
            &m2,
            true,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::MergedIntoBase
    );
    Ok(())
}

#[test]
fn reflog_and_shared_ref_helper_errors_fail_closed() -> Result<(), String> {
    let root = WtTempDir::new("gc-reflog-errs")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let m0 = init_repo(&main_repo)?;
    let wt_detached = root.path.join("wt-detached");
    run_git(&main_repo, &["worktree", "add", "-q", "--detach", &wt_detached.to_string_lossy()])?;
    fs::write(wt_detached.join("secret.txt"), "unmerged\n").map_err(|e| format!("{e}"))?;
    run_git(&wt_detached, &["add", "secret.txt"])?;
    run_git(&wt_detached, &["commit", "--quiet", "-m", "Add unmerged"])?;
    let b_sha = run_git(&wt_detached, &["rev-parse", "HEAD"])?;
    run_git(&wt_detached, &["checkout", "--quiet", "--detach", &m0])?;

    let missing_git = OsStr::new("/nonexistent/git");
    assert!(read_branch_reflog_oids_with(&main_repo, "main", missing_git).is_empty());
    assert!(
        read_branch_reflog_oids_with(&main_repo, "no-such-branch", OsStr::new("git")).is_empty()
    );
    assert!(is_commit_reachable_from_shared_ref_with(&main_repo, &b_sha, missing_git).is_err());
    assert!(
        is_commit_reachable_from_shared_ref_with(&root.path, &b_sha, OsStr::new("git")).is_err()
    );
    assert_eq!(
        verify_worktree_head_reflog_with(
            &main_repo,
            &wt_detached,
            &m0,
            None,
            &m0,
            true,
            missing_git
        ),
        WorktreeMergeStatus::Unknown
    );
    assert_eq!(
        verify_worktree_head_reflog_with(
            &main_repo,
            &root.path,
            &m0,
            None,
            &m0,
            true,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::Unknown
    );
    #[cfg(unix)]
    {
        let non_utf8 =
            write_executable_stub(&root.path, "git-bad-utf8", "#!/bin/sh\nprintf '\\377\\376'\n")?;
        assert!(read_branch_reflog_oids_with(&main_repo, "main", non_utf8.as_os_str()).is_empty());
        assert_eq!(
            verify_worktree_head_reflog_with(
                &main_repo,
                &wt_detached,
                &m0,
                None,
                &m0,
                true,
                non_utf8.as_os_str(),
            ),
            WorktreeMergeStatus::Unknown
        );
        let fail_merge_base = write_executable_stub(
            &root.path,
            "git-fail-mb",
            "#!/bin/sh\ncase \"$*\" in *\"merge-base\"*) exit 2;; esac\nexec git \"$@\"\n",
        )?;
        assert_eq!(
            verify_worktree_head_reflog_with(
                &main_repo,
                &wt_detached,
                &m0,
                None,
                &m0,
                true,
                fail_merge_base.as_os_str(),
            ),
            WorktreeMergeStatus::Unknown
        );
        let fail_for_each = write_executable_stub(
            &root.path,
            "git-fail-fer",
            "#!/bin/sh\ncase \"$*\" in *\"for-each-ref\"*) exit 1;; esac\nexec git \"$@\"\n",
        )?;
        assert_eq!(
            verify_worktree_head_reflog_with(
                &main_repo,
                &wt_detached,
                &m0,
                None,
                &m0,
                true,
                fail_for_each.as_os_str(),
            ),
            WorktreeMergeStatus::Unknown
        );
    }
    Ok(())
}

#[test]
fn handles_git_helper_error_paths_and_direct_reverify_boundaries() -> Result<(), String> {
    let root = WtTempDir::new("gc-errors")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _init = init_repo(&main_repo)?;
    let missing_git = OsStr::new("/nonexistent/symbiote-missing-git");

    let wt_race = root.path.join("wt-race");
    run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-race", &wt_race.to_string_lossy()])?;
    let base_sha = commit_and_merge_branch(&main_repo, &wt_race, "b-race", "r.txt")?;

    assert!(resolve_base_commit_with(&main_repo, "no-such-ref", OsStr::new("git")).is_err());
    assert!(resolve_base_commit_with(&main_repo, "HEAD", missing_git).is_err());
    assert!(list_worktrees_with(&root.path, OsStr::new("git")).is_err());
    assert!(list_worktrees_with(&main_repo, missing_git).is_err());
    assert_eq!(
        check_active_git_operations_with(&main_repo, missing_git),
        WorktreeCleanliness::StatusFailed
    );
    assert_eq!(
        check_worktree_cleanliness_with(&main_repo, &root.path, OsStr::new("git")),
        WorktreeCleanliness::StatusFailed
    );
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_race,
            true,
            None,
            None,
            &base_sha,
            true,
            OsStr::new("git")
        ),
        WorktreeMergeStatus::Unknown
    );
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_race,
            true,
            Some(&base_sha),
            None,
            &base_sha,
            true,
            missing_git
        ),
        WorktreeMergeStatus::Unknown
    );
    assert_eq!(
        check_worktree_merged_with(
            &main_repo,
            &wt_race,
            true,
            Some("deadbeefdeadbeef"),
            None,
            &base_sha,
            true,
            OsStr::new("git"),
        ),
        WorktreeMergeStatus::Unknown
    );

    let ctx = AuditContext {
        repo_root: &main_repo,
        primary_root: &main_repo,
        base_sha: &base_sha,
        base_is_durable: true,
        git_program: OsStr::new("git"),
        remove_timeout: Duration::from_secs(30),
    };
    let missing_entry = WorktreeAuditEntry {
        path: root.path.join("not-registered"),
        head_sha: Some(base_sha.clone()),
        branch: None,
        disposition: WorktreeDisposition::RemovableMerged,
        target_bytes: 0,
    };
    assert_eq!(
        reverify_worktree_still_removable_with(&ctx, &missing_entry, None, &|| Ok(Vec::new())),
        Ok(false)
    );
    let stale_sha_entry = WorktreeAuditEntry {
        path: wt_race.clone(),
        head_sha: Some("0000000000000000000000000000000000000000".to_owned()),
        branch: Some("b-race".to_owned()),
        disposition: WorktreeDisposition::RemovableMerged,
        target_bytes: 0,
    };
    assert_eq!(
        reverify_worktree_still_removable_with(&ctx, &stale_sha_entry, None, &|| Ok(Vec::new())),
        Ok(false)
    );
    let bad_git_ctx = AuditContext { git_program: missing_git, ..ctx };
    assert!(remove_single_worktree_with(&bad_git_ctx, &wt_race).is_err());
    Ok(())
}

#[test]
fn reverifies_candidates_before_apply_and_reports_partial_errors() -> Result<(), String> {
    let root = WtTempDir::new("gc-reverify")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _init = init_repo(&main_repo)?;
    let wt_race = root.path.join("wt-race");
    run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-race", &wt_race.to_string_lossy()])?;
    let base_sha = commit_and_merge_branch(&main_repo, &wt_race, "b-race", "r.txt")?;

    // Process enters worktree between audit and re-verify -> skipped!
    let call_count = AtomicUsize::new(0);
    let racy_probe = || {
        if call_count.fetch_add(1, Ordering::Relaxed) == 0 {
            Ok(Vec::new())
        } else {
            Ok(vec![wt_race.clone()])
        }
    };
    let apply_cfg = WtGcConfig { base_rev: base_sha.clone(), json: false, apply: true };
    let skipped_report =
        audit_worktrees_with(&main_repo, &apply_cfg, OsStr::new("git"), None, &racy_probe)?;
    assert_eq!(skipped_report.skipped_changed_paths.len(), 1);
    assert!(render_wt_gc_json(&skipped_report).contains("wt-race"));
    assert!(wt_race.is_dir());

    #[cfg(unix)]
    {
        let empty_sha_stub = write_executable_stub(&root.path, "git-empty", "#!/bin/sh\nexit 0\n")?;
        assert!(resolve_base_commit_with(&main_repo, "HEAD", empty_sha_stub.as_os_str()).is_err());
        let fail_list_stub = write_executable_stub(
            &root.path,
            "git-fail-list",
            "#!/bin/sh\ncase \"$*\" in *\"worktree list\"*) echo fail >&2; exit 1;; esac\nexec git \"$@\"\n",
        )?;
        assert!(
            audit_worktrees_with(
                &main_repo,
                &WtGcConfig { base_rev: base_sha.clone(), json: false, apply: false },
                fail_list_stub.as_os_str(),
                None,
                &|| Ok(Vec::new()),
            )
            .is_err()
        );
        // `reverify` fails closed when `read_worktree_head_reflog_bytes_with` fails on the candidate.
        let fail_reflog_stub = write_executable_stub(
            &root.path,
            "git-fail-reflog",
            "#!/bin/sh\ncase \"$*\" in *\"log -g\"*) exit 1;; esac\nexec git \"$@\"\n",
        )?;
        let fail_reflog_ctx = AuditContext {
            repo_root: &main_repo,
            primary_root: &main_repo,
            base_sha: &base_sha,
            base_is_durable: true,
            git_program: fail_reflog_stub.as_os_str(),
            remove_timeout: Duration::from_secs(30),
        };
        let race_entry = WorktreeAuditEntry {
            path: wt_race.clone(),
            head_sha: Some(run_git(&wt_race, &["rev-parse", "HEAD"])?),
            branch: Some("b-race".to_owned()),
            disposition: WorktreeDisposition::RemovableMerged,
            target_bytes: 0,
        };
        assert_eq!(
            reverify_worktree_still_removable_with(&fail_reflog_ctx, &race_entry, None, &|| Ok(
                Vec::new()
            ),),
            Ok(false)
        );
        // Reflog tip disagreeing with `fresh_wt.head_sha` fails re-verification immediately.
        let wrong_tip_stub = write_executable_stub(
            &root.path,
            "git-wrong-tip",
            "#!/bin/sh\ncase \"$*\" in *\"log -g\"*) printf '0000000000000000000000000000000000000000\\037commit: race\\0'; exit 0;; esac\nexec git \"$@\"\n",
        )?;
        let wrong_tip_ctx =
            AuditContext { git_program: wrong_tip_stub.as_os_str(), ..fail_reflog_ctx };
        assert_eq!(
            reverify_worktree_still_removable_with(&wrong_tip_ctx, &race_entry, None, &|| Ok(
                Vec::new()
            ),),
            Ok(false)
        );
    }
    Ok(())
}

#[test]
fn fails_closed_on_stubbed_git_list_status_remove_and_reverify_errors() -> Result<(), String> {
    let root = WtTempDir::new("gc-stubs")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _init = init_repo(&main_repo)?;
    let wt_race = root.path.join("wt-race");
    run_git(&main_repo, &["worktree", "add", "-q", "-b", "b-race", &wt_race.to_string_lossy()])?;
    let base_sha = commit_and_merge_branch(&main_repo, &wt_race, "b-race", "r.txt")?;
    #[cfg(unix)]
    {
        let empty_sha_stub = write_executable_stub(&root.path, "git-empty", "#!/bin/sh\nexit 0\n")?;
        let empty_list_stub = write_executable_stub(
            &root.path,
            "git-empty-list",
            "#!/bin/sh\ncase \"$*\" in *\"worktree list\"*) exit 0;; esac\nexec git \"$@\"\n",
        )?;
        assert!(
            audit_worktrees_with(
                &main_repo,
                &WtGcConfig { base_rev: base_sha.clone(), json: false, apply: false },
                empty_list_stub.as_os_str(),
                None,
                &|| Ok(Vec::new()),
            )
            .is_err()
        );
        assert_eq!(
            check_active_git_operations_with(&main_repo, empty_sha_stub.as_os_str()),
            WorktreeCleanliness::StatusFailed
        );
        let non_utf8_stub =
            write_executable_stub(&root.path, "git-nonutf8", "#!/bin/sh\nprintf '\\377\\376'\n")?;
        assert_eq!(
            check_active_git_operations_with(&main_repo, non_utf8_stub.as_os_str()),
            WorktreeCleanliness::StatusFailed
        );
        let status_fail_stub = write_executable_stub(
            &root.path,
            "git-status-fail",
            "#!/bin/sh\ncase \"$*\" in *\" status \"*) exit 1;; esac\nexec git \"$@\"\n",
        )?;
        assert_eq!(
            check_worktree_cleanliness_with(&main_repo, &wt_race, status_fail_stub.as_os_str()),
            WorktreeCleanliness::StatusFailed
        );
        let fail_rm_stub = write_executable_stub(
            &root.path,
            "git-fail-rm",
            "#!/bin/sh\ncase \"$*\" in *\"worktree remove\"*) echo submod >&2; exit 1;; esac\nexec git \"$@\"\n",
        )?;
        let res = run_gc_with(
            &main_repo,
            &["--base".to_owned(), base_sha.clone(), "--apply".to_owned()],
            fail_rm_stub.as_os_str(),
            None,
            &|| Ok(Vec::new()),
        );
        assert!(res.as_ref().is_err_and(|m| m.contains("wt-gc apply completed with 1 error(s)")));

        let list_count_file = root.path.join("list-count");
        let reverify_fail_stub = write_executable_stub(
            &root.path,
            "git-reverify-fail",
            &format!(
                "#!/bin/sh\ncase \"$*\" in *\"worktree list\"*)\n  if [ -f \"{}\" ]; then echo boom >&2; exit 1; fi\n  touch \"{}\"\n  ;;\nesac\nexec git \"$@\"\n",
                list_count_file.display(),
                list_count_file.display()
            ),
        )?;
        let rev_res = run_gc_with(
            &main_repo,
            &["--base".to_owned(), base_sha, "--apply".to_owned()],
            reverify_fail_stub.as_os_str(),
            None,
            &|| Ok(Vec::new()),
        );
        assert!(rev_res.as_ref().is_err_and(|m| m.contains("re-verification failed")));
    }

    Ok(())
}

#[test]
fn creates_tracked_worktrees_and_preserves_seeded_timestamps() -> Result<(), String> {
    let root = WtTempDir::new("wt-add")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let base_sha = init_repo(&main_repo)?;
    run_git(&main_repo, &["branch", "existing-br"])?;

    fs::write(main_repo.join(".env"), "RUSTC_WRAPPER=sccache\n").map_err(|e| format!("{e}"))?;
    fs::write(main_repo.join(".env.local"), "LOCAL=1\n").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join(".tools/verus")).map_err(|e| format!("{e}"))?;
    fs::write(main_repo.join(".tools/verus/bin"), "verus").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("target/debug")).map_err(|e| format!("{e}"))?;
    fs::write(main_repo.join("target/debug/art"), "compiled").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("target/release")).map_err(|e| format!("{e}"))?;
    fs::write(main_repo.join("target/release/art"), "opt").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("target/llvm-cov-target")).map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("xtask/target/debug")).map_err(|e| format!("{e}"))?;
    fs::write(main_repo.join("xtask/target/debug/xtask"), "bin").map_err(|e| format!("{e}"))?;
    drop(
        Command::new("touch")
            .args(["-t", "202001020304.05"])
            .arg(main_repo.join("target/debug/art"))
            .status(),
    );
    let src_mtime = fs::metadata(main_repo.join("target/debug/art"))
        .and_then(|m| m.modified())
        .map_err(|e| format!("src mtime: {e}"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        main_repo.join("target/debug"),
        main_repo.join("target/symlink-skip"),
    )
    .map_err(|e| format!("{e}"))?;

    let wt0 = root.path.join("wt-0");
    run_add(
        &main_repo,
        &[
            wt0.to_string_lossy().into_owned(),
            "--branch".to_owned(),
            "dkubb/add/wt0".to_owned(),
            "--no-seed".to_owned(),
        ],
    )?;
    let wt1 = root.path.join("wt-1");
    run_add(
        &main_repo,
        &[
            wt1.to_string_lossy().into_owned(),
            "--branch".to_owned(),
            "dkubb/add/wt1".to_owned(),
            "--base".to_owned(),
            base_sha.clone(),
        ],
    )?;
    let dst_mtime = fs::metadata(wt1.join("target/debug/art"))
        .and_then(|m| m.modified())
        .map_err(|e| format!("dst mtime: {e}"))?;
    assert_eq!(dst_mtime, src_mtime, "CoW seeding must preserve file timestamps");
    assert!(wt1.join(".env").is_file() && wt1.join(".env.local").is_file());
    assert!(wt1.join(".tools/verus/bin").is_file());
    assert!(wt1.join("xtask/target/debug/xtask").is_file());
    assert!(!wt1.join("target/llvm-cov-target").exists());
    assert!(!wt1.join("target/symlink-skip").exists());

    let wt2 = root.path.join("wt-2");
    run_add(
        &main_repo,
        &[
            wt2.to_string_lossy().into_owned(),
            "--existing".to_owned(),
            "existing-br".to_owned(),
            "--no-seed".to_owned(),
        ],
    )?;
    assert!(!wt2.join(".env").exists());

    let wt3 = root.path.join("wt-3");
    run_add(
        &main_repo,
        &[
            wt3.to_string_lossy().into_owned(),
            "--detach".to_owned(),
            "--base".to_owned(),
            base_sha,
            "--from".to_owned(),
            wt1.to_string_lossy().into_owned(),
        ],
    )?;
    assert!(wt3.join("target/debug/art").is_file());
    let reseed = seed_worktree_cow_with(&main_repo, &wt1, &[], OsStr::new("git"), OsStr::new("cp"));
    assert_eq!(reseed.seeded, Vec::<String>::new());
    assert_eq!(reseed.warnings, Vec::<String>::new());

    // Relative `<PATH>` and `--from` invoked from a subdirectory (`main_repo/sub`) resolve consistently against caller CWD.
    let subdir = main_repo.join("sub");
    fs::create_dir(&subdir).map_err(|e| format!("{e}"))?;
    run_add_with(
        &main_repo,
        Some(&subdir),
        &["../../wt-rel".to_owned(), "--detach".to_owned(), "--from".to_owned(), "..".to_owned()],
        OsStr::new("git"),
        OsStr::new("cp"),
    )?;
    assert!(root.path.join("wt-rel/target/debug/art").is_file());
    Ok(())
}

#[test]
fn skips_unignored_env_nested_worktrees_and_symlink_destination_ancestors() -> Result<(), String> {
    let root = WtTempDir::new("wt-add-guards")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&main_repo)?;
    fs::write(main_repo.join(".env"), "SECRET=1\n").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("target/debug")).map_err(|e| format!("{e}"))?;
    fs::write(main_repo.join("target/debug/bin"), "ok").map_err(|e| format!("{e}"))?;

    // Nested registered worktree under `main/target/nested-wt` or `main/.tools/nested-tools-wt` MUST be skipped,
    // abandoned `.symbiote-seed-*` staging dirs are skipped, creating inside `main/target/self-wt` MUST NOT self-copy,
    // AND seeding FROM `main/target/self-wt` into a sibling worktree STILL works despite `main` being an ancestor!
    fs::create_dir_all(main_repo.join("target/.symbiote-seed-999-0"))
        .map_err(|e| format!("{e}"))?;
    let nested_wt = main_repo.join("target/nested-wt");
    run_git(&main_repo, &["worktree", "add", "-q", "--detach", &nested_wt.to_string_lossy()])?;
    let nested_tools_wt = main_repo.join(".tools/nested-tools-wt");
    run_git(
        &main_repo,
        &["worktree", "add", "-q", "--detach", &nested_tools_wt.to_string_lossy()],
    )?;
    let self_wt = main_repo.join("target/self-wt");
    run_add(&main_repo, &[self_wt.to_string_lossy().into_owned(), "--detach".to_owned()])?;
    assert!(self_wt.join("target/debug/bin").is_file());
    assert!(!self_wt.join("target/nested-wt").exists());
    assert!(!self_wt.join("target/self-wt").exists());
    assert!(!self_wt.join("target/.symbiote-seed-999-0").exists());
    assert!(!self_wt.join(".tools/nested-tools-wt").exists());
    assert!(!path_overlaps_other_worktree(
        &self_wt.join("target/debug"),
        &super::canonical_or_original(&self_wt),
        &super::canonical_or_original(&root.path.join("from-nested")),
        &[super::canonical_or_original(&main_repo), super::canonical_or_original(&self_wt)],
    ));
    assert!(path_overlaps_other_worktree(
        &nested_wt.join("README.md"),
        &super::canonical_or_original(&main_repo),
        &super::canonical_or_original(&root.path.join("from-main")),
        &[super::canonical_or_original(&main_repo), super::canonical_or_original(&nested_wt)],
    ));
    assert!(path_overlaps_other_worktree(
        &main_repo.join("target/debug"),
        &super::canonical_or_original(&root.path.join("other-src")),
        &super::canonical_or_original(&main_repo),
        &[],
    ));

    // Older revision lacking `target/` in `.gitignore` MUST skip `.env` seeding (refusing unignored secret staging)!
    let wt_no_target_ignore = root.path.join("wt-no-target-ignore");
    run_add(
        &main_repo,
        &[
            wt_no_target_ignore.to_string_lossy().into_owned(),
            "--detach".to_owned(),
            "--no-seed".to_owned(),
        ],
    )?;
    fs::write(wt_no_target_ignore.join(".gitignore"), ".env\n").map_err(|e| format!("{e}"))?;
    let no_stage_out = seed_worktree_cow_with(
        &main_repo,
        &wt_no_target_ignore,
        &[],
        OsStr::new("git"),
        OsStr::new("cp"),
    );
    assert!(!wt_no_target_ignore.join(".env").exists());
    assert!(no_stage_out.warnings.iter().any(|w| w.contains("secret staging")));

    // `run_add_with` fails closed (skips seeding with warning) if `git worktree list` fails after creation.
    #[cfg(unix)]
    {
        let fail_list_add = write_executable_stub(
            &root.path,
            "git-fail-list-add",
            "#!/bin/sh\ncase \"$*\" in *\"worktree list\"*) exit 1;; esac\nexec git \"$@\"\n",
        )?;
        let wt_fail_list = root.path.join("wt-fail-list");
        run_add_with(
            &main_repo,
            None,
            &[wt_fail_list.to_string_lossy().into_owned(), "--detach".to_owned()],
            fail_list_add.as_os_str(),
            OsStr::new("cp"),
        )?;
        assert!(!wt_fail_list.join(".env").exists());
    }
    Ok(())
}

#[test]
fn skips_unignored_env_and_rejects_symlink_destination_ancestors() -> Result<(), String> {
    let root = WtTempDir::new("wt-add-sym-ignore")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&main_repo)?;
    fs::write(main_repo.join(".env"), "SECRET=1\n").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("target/debug")).map_err(|e| format!("{e}"))?;
    fs::write(main_repo.join("target/debug/bin"), "ok").map_err(|e| format!("{e}"))?;

    let wt = root.path.join("wt-guard");
    run_add(
        &main_repo,
        &[wt.to_string_lossy().into_owned(), "--detach".to_owned(), "--no-seed".to_owned()],
    )?;

    // Older revision lacking `.env` in `.gitignore` MUST skip `.env` seeding with warning!
    fs::write(wt.join(".gitignore"), "target/\n").map_err(|e| format!("{e}"))?;
    let unignored_outcome =
        seed_worktree_cow_with(&main_repo, &wt, &[], OsStr::new("git"), OsStr::new("cp"));
    assert!(!wt.join(".env").exists());
    assert!(unignored_outcome.warnings.iter().any(|w| w.contains("gitignored")));

    // Destination symlink ancestor (`dest/target -> ../outside`) is rejected without escaping!
    #[cfg(unix)]
    {
        let wt_sym = root.path.join("wt-sym");
        run_add(
            &main_repo,
            &[wt_sym.to_string_lossy().into_owned(), "--detach".to_owned(), "--no-seed".to_owned()],
        )?;
        let outside = root.path.join("outside-shared");
        fs::create_dir(&outside).map_err(|e| format!("{e}"))?;
        std::os::unix::fs::symlink(&outside, wt_sym.join("target")).map_err(|e| format!("{e}"))?;
        assert!(ensure_no_symlink_components(&wt_sym, &["target"]).is_err());
        assert!(prepare_ignored_env_stage_dir(&wt_sym, OsStr::new("git")).is_err());
        let mut outcome = SeedOutcome::default();
        seed_target_dir_cow_with(
            &main_repo,
            &wt_sym,
            &["target"],
            "target",
            &[],
            OsStr::new("git"),
            OsStr::new("cp"),
            &mut outcome,
        );
        assert_eq!(outcome.seeded, Vec::<String>::new());
        assert_eq!(outcome.warnings.len(), 1);
        assert!(!outside.join("debug").exists());
    }
    // Regular file at `target` blocks `prepare_ignored_env_stage_dir` `create_dir_all`.
    fs::remove_dir_all(wt.join("target")).map_err(|e| format!("{e}"))?;
    fs::write(wt.join("target"), "blocking-file").map_err(|e| format!("{e}"))?;
    assert!(prepare_ignored_env_stage_dir(&wt, OsStr::new("git")).is_err());
    Ok(())
}

#[test]
fn rejects_invalid_wt_add_targets_and_bad_tools() -> Result<(), String> {
    let root = WtTempDir::new("wt-add-errors")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&main_repo)?;
    fs::write(main_repo.join(".env"), "A=1\n").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join(".tools")).map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("target/debug")).map_err(|e| format!("{e}"))?;

    let existing_dir = root.path.join("already-here");
    fs::create_dir(&existing_dir).map_err(|e| format!("{e}"))?;
    assert!(
        run_add(&main_repo, &[existing_dir.to_string_lossy().into_owned(), "--detach".to_owned()])
            .is_err()
    );
    let wt4 = root.path.join("wt-4");
    assert!(
        run_add(
            &main_repo,
            &[
                wt4.to_string_lossy().into_owned(),
                "--detach".to_owned(),
                "--from".to_owned(),
                root.path.join("missing-src").to_string_lossy().into_owned(),
            ],
        )
        .is_err()
    );
    assert!(
        run_add(
            &main_repo,
            &[wt4.to_string_lossy().into_owned(), "--existing".to_owned(), "no-such".to_owned()],
        )
        .is_err()
    );
    // `--branch` on an existing branch name fails inside `git worktree add`.
    assert!(
        run_add(
            &main_repo,
            &[
                wt4.to_string_lossy().into_owned(),
                "--branch".to_owned(),
                "main".to_owned(),
                "--no-seed".to_owned(),
            ],
        )
        .is_err()
    );
    // `--existing` rejects a tag (does not silently detach HEAD).
    run_git(&main_repo, &["tag", "v0.1.0"])?;
    assert!(
        run_add(
            &main_repo,
            &[wt4.to_string_lossy().into_owned(), "--existing".to_owned(), "v0.1.0".to_owned()],
        )
        .is_err()
    );
    assert!(
        run_add_with(
            &main_repo,
            None,
            &[wt4.to_string_lossy().into_owned(), "--existing".to_owned(), "main".to_owned()],
            OsStr::new("/nonexistent/git"),
            OsStr::new("cp"),
        )
        .is_err()
    );
    assert!(run_add_with(&main_repo, None, &[], OsStr::new("git"), OsStr::new("cp"),).is_err());
    assert!(
        run_add_with(
            &main_repo,
            None,
            &[wt4.to_string_lossy().into_owned(), "--detach".to_owned(), "--no-seed".to_owned()],
            OsStr::new("/nonexistent/git"),
            OsStr::new("cp"),
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn handles_bad_cow_copy_tools_and_missing_stage_parents() -> Result<(), String> {
    let root = WtTempDir::new("wt-add-bad-cp")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&main_repo)?;
    fs::write(main_repo.join(".env"), "A=1\n").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("target/debug")).map_err(|e| format!("{e}"))?;
    let existing_dir = root.path.join("existing");
    fs::create_dir(&existing_dir).map_err(|e| format!("{e}"))?;
    assert!(
        cow_copy_with_timeout(
            OsStr::new("/nonexistent/cp"),
            &main_repo.join(".env"),
            &existing_dir.join("x"),
            &existing_dir,
            Duration::from_secs(5),
        )
        .is_err()
    );
    assert!(
        cow_copy_with_timeout(
            OsStr::new("cp"),
            &main_repo.join("no-such"),
            &existing_dir.join("x"),
            &existing_dir,
            Duration::from_secs(5),
        )
        .is_err()
    );
    assert!(
        cow_copy_with_timeout(
            OsStr::new("cp"),
            &main_repo.join(".env"),
            &existing_dir.join("x"),
            &root.path.join("no-such-stage-parent"),
            Duration::from_secs(5),
        )
        .is_err()
    );
    let wt_warn = root.path.join("wt-warn");
    run_add_with(
        &main_repo,
        None,
        &[wt_warn.to_string_lossy().into_owned(), "--detach".to_owned()],
        OsStr::new("git"),
        OsStr::new("/nonexistent/cp"),
    )?;
    assert!(wt_warn.is_dir());
    let mut noop = SeedOutcome::default();
    seed_target_dir_cow_with(
        &main_repo,
        &wt_warn,
        &[".env"],
        ".env",
        &[],
        OsStr::new("git"),
        OsStr::new("cp"),
        &mut noop,
    );
    assert_eq!(noop.seeded, Vec::<String>::new());
    Ok(())
}

#[test]
fn cleans_partial_copies_on_timeout_and_surfaces_seeding_warnings() -> Result<(), String> {
    let root = WtTempDir::new("wt-add-cleanup")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&main_repo)?;
    fs::write(main_repo.join(".env"), "A=1\n").map_err(|e| format!("{e}"))?;
    fs::create_dir_all(main_repo.join("target/debug")).map_err(|e| format!("{e}"))?;
    let existing_dir = root.path.join("existing");
    fs::create_dir(&existing_dir).map_err(|e| format!("{e}"))?;

    let partial_file = root.path.join("partial-file");
    let partial_dir = root.path.join("partial-dir");
    fs::write(&partial_file, "x").map_err(|e| format!("{e}"))?;
    fs::create_dir(&partial_dir).map_err(|e| format!("{e}"))?;
    remove_partial_path(&partial_file)?;
    remove_partial_path(&partial_dir)?;
    remove_partial_path(&root.path.join("no-such-partial"))?;
    assert!(!partial_file.exists() && !partial_dir.exists());

    // Pre-existing file AND pre-existing dir destinations MUST NEVER be clobbered or deleted!
    let concurrent_file = root.path.join("concurrent-file");
    fs::write(&concurrent_file, "keep-me\n").map_err(|e| format!("{e}"))?;
    let conc_file_err = cow_copy_with_timeout(
        OsStr::new("cp"),
        &main_repo.join(".env"),
        &concurrent_file,
        &existing_dir,
        Duration::from_secs(5),
    );
    assert!(conc_file_err.as_ref().is_err_and(|m| m.contains("failed to publish staged file")));
    assert_eq!(fs::read_to_string(&concurrent_file).map_err(|e| format!("{e}"))?, "keep-me\n");

    let src_dir = root.path.join("src-dir");
    fs::create_dir(&src_dir).map_err(|e| format!("{e}"))?;
    let concurrent_dir = root.path.join("concurrent-dir");
    fs::create_dir(&concurrent_dir).map_err(|e| format!("{e}"))?;
    let conc_dir_err = cow_copy_with_timeout(
        OsStr::new("cp"),
        &src_dir,
        &concurrent_dir,
        &existing_dir,
        Duration::from_secs(5),
    );
    assert!(conc_dir_err.as_ref().is_err_and(|m| m.contains("appeared concurrently")));
    assert!(concurrent_dir.is_dir());

    #[cfg(unix)]
    {
        // Stub `cp` writes partial file to staging then sleeps past 1s timeout -> staging removed!
        let slow_cp = write_executable_stub(
            &root.path,
            "slow-cp",
            "#!/bin/sh\neval \"dst=\\$$#\"\necho partial > \"$dst\"\nexec sleep 5\n",
        )?;
        let timed_dst = root.path.join("timed-out-copy");
        let timeout_err = cow_copy_with_timeout(
            slow_cp.as_os_str(),
            &main_repo.join(".env"),
            &timed_dst,
            &existing_dir,
            Duration::from_secs(1),
        );
        assert!(timeout_err.is_err());
        assert!(!timed_dst.exists(), "partial file must not appear on cp timeout");

        // Stub `cp` exits 0 without creating staging -> `fs::rename` fails cleanly!
        let noop_cp = write_executable_stub(&root.path, "noop-cp", "#!/bin/sh\nexit 0\n")?;
        let missing_stage_dst = root.path.join("missing-stage");
        let rename_err = cow_copy_with_timeout(
            noop_cp.as_os_str(),
            &main_repo.join(".env"),
            &missing_stage_dst,
            &existing_dir,
            Duration::from_secs(5),
        );
        assert!(rename_err.as_ref().is_err_and(|m| m.contains("failed to move staged CoW copy")));
    }
    Ok(())
}

#[test]
fn surfaces_unreadable_source_blocked_dest_and_cleanup_warnings() -> Result<(), String> {
    let root = WtTempDir::new("wt-add-warns")?;
    let main_repo = root.path.join("main");
    fs::create_dir(&main_repo).map_err(|e| format!("{e}"))?;
    let _base = init_repo(&main_repo)?;
    let existing_dir = root.path.join("existing");
    fs::create_dir(&existing_dir).map_err(|e| format!("{e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Unreadable source target dir + blocked dest target dir record warnings without failing.
        let unr_src = root.path.join("unr-src");
        fs::create_dir_all(unr_src.join("target")).map_err(|e| format!("{e}"))?;
        fs::set_permissions(unr_src.join("target"), fs::Permissions::from_mode(0o000))
            .map_err(|e| format!("{e}"))?;
        let mut unr_out = SeedOutcome::default();
        let wt_dest = root.path.join("wt-dest");
        run_add(
            &main_repo,
            &[
                wt_dest.to_string_lossy().into_owned(),
                "--detach".to_owned(),
                "--no-seed".to_owned(),
            ],
        )?;
        seed_target_dir_cow_with(
            &unr_src,
            &wt_dest,
            &["target"],
            "target",
            &[],
            OsStr::new("git"),
            OsStr::new("cp"),
            &mut unr_out,
        );
        fs::set_permissions(unr_src.join("target"), fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{e}"))?;
        assert_eq!(unr_out.warnings.len(), 1);

        let blocked_dst = root.path.join("blocked-dst");
        run_add(
            &main_repo,
            &[
                blocked_dst.to_string_lossy().into_owned(),
                "--detach".to_owned(),
                "--no-seed".to_owned(),
            ],
        )?;
        fs::write(blocked_dst.join("xtask"), "not-a-dir").map_err(|e| format!("{e}"))?;
        let mut blk_out = SeedOutcome::default();
        seed_target_dir_cow_with(
            &main_repo,
            &blocked_dst,
            &["xtask", "target"],
            "xtask/target",
            &[],
            OsStr::new("git"),
            OsStr::new("cp"),
            &mut blk_out,
        );
        fs::create_dir_all(main_repo.join("xtask/target/debug")).map_err(|e| format!("{e}"))?;
        seed_target_dir_cow_with(
            &main_repo,
            &blocked_dst,
            &["xtask", "target"],
            "xtask/target",
            &[],
            OsStr::new("git"),
            OsStr::new("cp"),
            &mut blk_out,
        );
        assert_eq!(blk_out.warnings.len(), 1);

        // Cleanup failure inside read-only parent directory is surfaced cleanly.
        let ro_parent = root.path.join("ro-parent");
        fs::create_dir(&ro_parent).map_err(|e| format!("{e}"))?;
        let stuck_dst = ro_parent.join("stuck");
        fs::write(&stuck_dst, "old").map_err(|e| format!("{e}"))?;
        fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o555))
            .map_err(|e| format!("{e}"))?;
        let cleanup_note = cleanup_note_for(&stuck_dst);
        fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("{e}"))?;
        assert!(cleanup_note.contains("cleanup failed"));
    }
    Ok(())
}
