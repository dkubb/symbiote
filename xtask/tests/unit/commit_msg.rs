use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
    CommitAuditMode, CommitMsgConfig, CommitRangeSpec, CommitRecord, DEFAULT_COMMIT_MSG_BASELINE,
    ResolvedCandidateRange, ensure_not_shallow_with, is_canonical_merge_subject,
    load_task_ids_from_manifest, parse_candidate_commits_stdout, parse_commit_msg_args,
    parse_commit_range, parse_is_shallow_output, parse_non_merge_commits_stdout,
    parse_resolved_commit_sha, parse_resolved_rev_args, peel_commit_sha_with,
    read_candidate_commits_with, read_commit_timestamp_with, resolve_candidate_range_with,
    run_and_print_with, run_with_baseline, run_with_baseline_and_git,
    validate_candidate_commit_message, validate_candidate_commits_with, validate_commit_message,
};
use crate::domain::{AtomicCommitVerb, TaskId};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct CommitTempDir {
    path: PathBuf,
}

impl CommitTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("symbiote-commit-msg-{label}-{pid}-{seq}"));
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

impl Drop for CommitTempDir {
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
        return Err(format!("git {args:?} failed with {}: {}", output.status, stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn run_git_env(dir: &Path, envs: &[(&str, &str)], args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    let output = cmd.output().map_err(|err| format!("failed to run git {args:?}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {args:?} failed with {}: {}", output.status, stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn run_git_ok(dir: &Path, args: &[&str]) -> Result<(), String> {
    run_git(dir, args).map(|_| ())
}

fn run_git_env_ok(dir: &Path, envs: &[(&str, &str)], args: &[&str]) -> Result<(), String> {
    run_git_env(dir, envs, args).map(|_| ())
}

fn sample_task_ids() -> Result<BTreeSet<TaskId>, String> {
    let mut set = BTreeSet::new();
    for raw in ["T-TASK-ONE", "T-TASK-TWO", "T-SDLC-SOP"] {
        let id = TaskId::try_new(raw.to_owned()).map_err(|err| err.to_string())?;
        set.insert(id);
    }
    Ok(set)
}

#[test]
fn parses_default_and_explicit_commit_ranges_and_rejects_invalid_args() {
    assert_eq!(parse_commit_range(&[]), Ok(CommitRangeSpec::DefaultSinceBaseline));
    assert_eq!(
        parse_commit_range(&["origin/main..HEAD".to_owned()]),
        Ok(CommitRangeSpec::Explicit("origin/main..HEAD".to_owned()))
    );
    assert_eq!(
        parse_commit_msg_args(&["--candidate".to_owned(), " origin/main..HEAD ".to_owned()]),
        Ok(CommitMsgConfig {
            mode: CommitAuditMode::Candidate,
            range: CommitRangeSpec::Explicit("origin/main..HEAD".to_owned()),
        })
    );
    assert!(parse_commit_range(&["--unknown".to_owned()]).is_err());
    assert!(parse_commit_range(&["   ".to_owned()]).is_err());
    assert!(parse_commit_range(&[" -leading-dash".to_owned()]).is_err());
    assert!(parse_commit_range(&["a..b".to_owned(), "c..d".to_owned()]).is_err());
    assert!(parse_commit_msg_args(&["--candidate".to_owned()]).is_err());
    assert!(parse_commit_msg_args(&["--candidate".to_owned(), "   ".to_owned()]).is_err());
    assert!(parse_commit_msg_args(&["--candidate".to_owned(), "--bad".to_owned()]).is_err());
    assert!(parse_commit_msg_args(&["--candidate".to_owned(), " -bad".to_owned()]).is_err());
    assert!(
        parse_commit_msg_args(&["--candidate".to_owned(), "a..b".to_owned(), "extra".to_owned()])
            .is_err()
    );
    assert_eq!(DEFAULT_COMMIT_MSG_BASELINE.len(), 40);
    assert!(DEFAULT_COMMIT_MSG_BASELINE.starts_with("d766ad76"));
}

#[test]
fn accepts_valid_atomic_subjects_task_trailers_and_optional_generated_by() -> Result<(), String> {
    let ids = sample_task_ids()?;

    for &verb in AtomicCommitVerb::members() {
        let msg = format!("{} sample change\n\nTask: T-TASK-ONE\n", verb.as_str());
        assert_eq!(
            validate_commit_message("1234567890abcdef", &msg, &ids),
            Ok(()),
            "verb `{}` should be accepted",
            verb.as_str()
        );
    }

    let with_body_and_generated = "\
Change recursive-ratchet.md to mark commit-msg gate active

Update SDLC documentation to match active CI enforcement.

Task: T-SDLC-SOP
Generated-by: antigravity/gemini-3.1-pro
Co-authored-by: Dan Kubb <dan.kubb@gmail.com>
";
    assert_eq!(validate_commit_message("abcdef0123456789", with_body_and_generated, &ids), Ok(()));

    let multi_task = "\
Add shared helper across two tasks

Task: T-TASK-ONE
Task: T-TASK-TWO
";
    assert_eq!(validate_commit_message("abcdef0123456789", multi_task, &ids), Ok(()));

    // Trailing blank lines and RFC822 folded trailer continuation lines (space onto non-empty,
    // tab onto empty) are accepted cleanly.
    let folded_and_trailing_blanks = "\
Add folded trailer support

Generated-by: antigravity
  continuation-line
Co-authored-by:
\tDan Kubb <dan.kubb@gmail.com>
Task: T-TASK-ONE

   
";
    assert_eq!(
        validate_commit_message("abcdef0123456789", folded_and_trailing_blanks, &ids),
        Ok(())
    );

    Ok(())
}

#[test]
fn rejects_missing_unknown_or_malformed_trailers_and_wip_or_non_atomic_subjects()
-> Result<(), String> {
    let ids = sample_task_ids()?;

    for (label, msg, expected_fragment) in [
        ("empty message", "", "empty commit message"),
        ("blank subject line", "   \n\nTask: T-TASK-ONE\n", "empty subject line"),
        ("wip uppercase", "[WIP] checkpoint\n\nTask: T-TASK-ONE\n", "[WIP]"),
        ("wip lowercase", "[wip] checkpoint\n\nTask: T-TASK-ONE\n", "[WIP]"),
        (
            "fixup autosquash",
            "fixup! Add parser check\n\nTask: T-TASK-ONE\n",
            "autosquash `fixup!`",
        ),
        (
            "squash autosquash",
            "squash! Add parser check\n\nTask: T-TASK-ONE\n",
            "autosquash `squash!`",
        ),
        (
            "amend autosquash",
            "amend! Add parser check\n\nTask: T-TASK-ONE\n",
            "autosquash `amend!`",
        ),
        (
            "fixup missing space is non-atomic verb",
            "fixup!Add parser check\n\nTask: T-TASK-ONE\n",
            "atomic-changes",
        ),
        (
            "leading non-breaking space in subject",
            "\u{00a0}Add parser check\n\nTask: T-TASK-ONE\n",
            "atomic-changes",
        ),
        (
            "leading vertical tab in subject",
            "\x0bAdd parser check\n\nTask: T-TASK-ONE\n",
            "atomic-changes",
        ),
        (
            "vertical tab in task value",
            "Add parser check\n\nTask: \x0bT-TASK-ONE\n",
            "invalid `Task:` trailer value",
        ),
        (
            "non-breaking space separator before trailer",
            "Add parser check\n\u{00a0}\nTask: T-TASK-ONE\n",
            "missing a required `Task: <ID>`",
        ),
        ("single word subject", "Add\n\nTask: T-TASK-ONE\n", "<Verb> <summary>"),
        ("non-atomic verb", "Update parser\n\nTask: T-TASK-ONE\n", "atomic-changes"),
        ("missing trailer block", "Add parser check\n", "missing a required `Task: <ID>`"),
        (
            "only generated-by trailer",
            "Add parser check\n\nGenerated-by: antigravity\n",
            "missing a required `Task: <ID>`",
        ),
        (
            "indented line without prior trailer",
            "Add parser check\n\n  indented orphan line\n",
            "not a valid git trailer block",
        ),
        (
            "task buried in body prose",
            "Add parser check\n\nTask: T-TASK-ONE\n\nTrailing prose paragraph.\n",
            "not a valid git trailer block",
        ),
        (
            "unknown task ID",
            "Add parser check\n\nTask: T-DOES-NOT-EXIST\n",
            "unknown `Task: T-DOES-NOT-EXIST`",
        ),
        ("empty task value", "Add parser check\n\nTask:\n", "invalid `Task:` trailer value"),
        (
            "non-canonical task casing",
            "Add parser check\n\ntask: T-TASK-ONE\n",
            "non-canonical `task:`",
        ),
        (
            "empty generated-by value",
            "Add parser check\n\nTask: T-TASK-ONE\nGenerated-by:   \n",
            "empty `Generated-by:`",
        ),
    ] {
        let err = validate_commit_message("deadbeef01234567", msg, &ids)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail validation"))?;
        assert!(
            err.contains(expected_fragment),
            "case `{label}` expected `{expected_fragment}`, got: {err}"
        );
    }

    Ok(())
}

#[test]
fn validates_commit_ranges_after_baseline_ignores_merges_and_fails_on_bad_commits()
-> Result<(), String> {
    let dir = CommitTempDir::new("git-range")?;
    run_git_ok(&dir.path, &["init", "--quiet"])?;
    run_git_ok(&dir.path, &["config", "user.email", "test@example.com"])?;
    run_git_ok(&dir.path, &["config", "user.name", "Test User"])?;

    dir.write(
        "plan.yaml",
        concat!(
            "tasks:\n",
            "- id: T-TASK-ONE\n",
            "  title: First task\n",
            "  status: pending\n",
            "- id: T-SDLC-SOP\n",
            "  title: SDLC doc task\n",
            "  status: pending\n",
        ),
    )?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    // Pre-baseline commit intentionally lacks a `Task:` trailer and must NOT be rejected.
    run_git_ok(&dir.path, &["commit", "--quiet", "-m", "Historical pre-gate commit"])?;
    let baseline = run_git(&dir.path, &["rev-parse", "HEAD"])?;

    // Empty range at baseline passes cleanly with 0 commits checked.
    assert_eq!(run_with_baseline(&dir.path, &[], &baseline), Ok(0));

    // Add a valid commit on a feature branch and merge it with `--no-ff` (no `Task:` on merge).
    run_git_ok(&dir.path, &["checkout", "--quiet", "-b", "feature"])?;
    dir.write("a.txt", "one\n")?;
    run_git_ok(&dir.path, &["add", "a.txt"])?;
    run_git_ok(
        &dir.path,
        &[
            "commit",
            "--quiet",
            "-m",
            "Add feature file",
            "-m",
            "Task: T-TASK-ONE\nGenerated-by: test-runner",
        ],
    )?;
    run_git_ok(&dir.path, &["checkout", "--quiet", "-"])?;
    run_git_ok(
        &dir.path,
        &["merge", "--quiet", "--no-ff", "feature", "-m", "Merge feature into main"],
    )?;

    // `--no-merges` skips the merge commit while verifying the feature commit.
    assert_eq!(run_with_baseline(&dir.path, &[], &baseline), Ok(1));

    // Unreachable baseline SHA fails closed with `fetch-depth: 0` guidance.
    let unreachable_err =
        run_with_baseline(&dir.path, &[], "0000000000000000000000000000000000000000")
            .err()
            .ok_or_else(|| "expected unreachable baseline SHA to fail".to_owned())?;
    assert!(unreachable_err.contains("fetch-depth: 0"));

    // Adding a commit without a `Task:` trailer fails both default baseline and explicit range.
    dir.write("b.txt", "two\n")?;
    run_git_ok(&dir.path, &["add", "b.txt"])?;
    run_git_ok(&dir.path, &["commit", "--quiet", "-m", "Add file missing trailer"])?;

    let missing_err = run_with_baseline(&dir.path, &[], &baseline)
        .err()
        .ok_or_else(|| "expected commit missing Task trailer to fail".to_owned())?;
    assert!(missing_err.contains("missing a required `Task: <ID>`"));

    let explicit_err = run_with_baseline(&dir.path, &["HEAD~1..HEAD".to_owned()], &baseline)
        .err()
        .ok_or_else(|| "expected explicit range check to fail".to_owned())?;
    assert!(explicit_err.contains("missing a required `Task: <ID>`"));

    // Explicit valid range through `run` exercises default/explicit runner output formatting.
    assert_eq!(super::run(&dir.path, &[format!("{baseline}..HEAD~1")]), Ok(()));

    // Invalid git revision range fails closed.
    let bad_rev_err = super::run(&dir.path, &["not-a-real-ref..HEAD".to_owned()])
        .err()
        .ok_or_else(|| "expected invalid git range to fail".to_owned())?;
    assert!(bad_rev_err.contains("`git log` failed"));

    // Malformed plan.yaml manifests fail closed across every structural error path.
    let bad_dir = CommitTempDir::new("commit-msg-bad-plans")?;
    let missing_plan = run_with_baseline(&bad_dir.path, &["HEAD".to_owned()], &baseline)
        .err()
        .ok_or_else(|| "expected missing plan.yaml to fail".to_owned())?;
    assert!(missing_plan.contains("missing plan manifest"));

    for (yaml, needle) in [
        (":::invalid:::\n  [", "failed to parse YAML"),
        ("- bare_list\n", "expected top-level YAML mapping"),
        ("other: []\n", "missing `tasks:` sequence"),
        ("tasks:\n  - not_a_mapping\n", "is not a YAML mapping"),
        ("tasks:\n  - title: missing id\n", "is missing string `id`"),
        ("tasks:\n  - id: \"\"\n", "has invalid or empty `id`"),
    ] {
        bad_dir.write("plan.yaml", yaml)?;
        let err = run_with_baseline(&bad_dir.path, &["HEAD".to_owned()], &baseline)
            .err()
            .ok_or_else(|| format!("expected `{needle}` error for YAML `{yaml}`"))?;
        assert!(err.contains(needle), "expected `{needle}` in `{err}`");
    }

    Ok(())
}

#[test]
fn resolves_task_trailers_across_plan_yaml_and_optional_archive() -> Result<(), String> {
    let dir = CommitTempDir::new("git-archive-range")?;
    run_git_ok(&dir.path, &["init", "--quiet"])?;
    run_git_ok(&dir.path, &["config", "user.email", "test@example.com"])?;
    run_git_ok(&dir.path, &["config", "user.name", "Test User"])?;

    dir.write("plan.yaml", "tasks:\n- id: T-LIVE\n  status: pending\n")?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    run_git_ok(&dir.path, &["commit", "--quiet", "-m", "Baseline commit"])?;
    let baseline = run_git(&dir.path, &["rev-parse", "HEAD"])?;

    dir.write("work.txt", "done\n")?;
    run_git_ok(&dir.path, &["add", "work.txt"])?;
    run_git_ok(
        &dir.path,
        &["commit", "--quiet", "-m", "Add historical change", "-m", "Task: T-ARCHIVED-ONE"],
    )?;

    // Without docs/plan-archive.yaml, T-ARCHIVED-ONE is unknown.
    let unknown = run_with_baseline(&dir.path, &[], &baseline);
    assert!(unknown.as_ref().is_err_and(|m| m.contains("unknown `Task: T-ARCHIVED-ONE`")));

    // With docs/plan-archive.yaml listing T-ARCHIVED-ONE, commit-msg resolves it cleanly.
    dir.write("docs/plan-archive.yaml", "tasks:\n- id: T-ARCHIVED-ONE\n  status: completed\n")?;
    assert_eq!(run_with_baseline(&dir.path, &[], &baseline), Ok(1));

    // Malformed docs/plan-archive.yaml fails closed.
    dir.write("docs/plan-archive.yaml", "other: []\n")?;
    let bad_archive = run_with_baseline(&dir.path, &[], &baseline);
    assert!(bad_archive.as_ref().is_err_and(|m| m.contains("missing `tasks:` sequence")));

    Ok(())
}

#[test]
fn reports_manifest_read_git_spawn_utf8_record_and_default_range_print_paths() -> Result<(), String>
{
    let dir = CommitTempDir::new("git-edge-paths")?;
    run_git_ok(&dir.path, &["init", "--quiet"])?;
    run_git_ok(&dir.path, &["config", "user.email", "test@example.com"])?;
    run_git_ok(&dir.path, &["config", "user.name", "Test User"])?;
    dir.write("plan.yaml", "tasks:\n- id: T-LIVE\n  status: pending\n")?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    run_git_ok(&dir.path, &["commit", "--quiet", "-m", "Baseline commit"])?;
    let baseline = run_git(&dir.path, &["rev-parse", "HEAD"])?;

    // Default-since-baseline formatting path inside `run_and_print_with`.
    assert_eq!(run_and_print_with(&dir.path, &[], &baseline, OsStr::new("git")), Ok(()));

    // Invalid args rejected immediately by both `run_and_print_with` and `run_with_baseline_and_git`.
    let bad_args =
        run_and_print_with(&dir.path, &["--bad".to_owned()], &baseline, OsStr::new("git"));
    assert!(bad_args.as_ref().is_err_and(|m| m.contains("unsupported commit-msg arguments")));
    let bad_baseline_args =
        run_with_baseline_and_git(&dir.path, &["--bad".to_owned()], &baseline, OsStr::new("git"));
    assert!(
        bad_baseline_args.as_ref().is_err_and(|m| m.contains("unsupported commit-msg arguments"))
    );

    // Missing file triggers `load_task_ids_from_manifest` read error.
    let mut ids = BTreeSet::new();
    let read_err = load_task_ids_from_manifest(&dir.path.join("does-not-exist.yaml"), &mut ids);
    assert!(read_err.as_ref().is_err_and(|m| m.contains("failed to read")));

    // Missing git binary triggers both `merge-base` and `git log` spawn error paths.
    let missing_git = OsStr::new("/nonexistent/symbiote-missing-git");
    let merge_base_err = run_with_baseline_and_git(&dir.path, &[], &baseline, missing_git);
    assert!(
        merge_base_err
            .as_ref()
            .is_err_and(|m| m.contains("failed to run `git merge-base --is-ancestor`"))
    );
    let log_err =
        run_with_baseline_and_git(&dir.path, &["HEAD..HEAD".to_owned()], &baseline, missing_git);
    assert!(log_err.as_ref().is_err_and(|m| m.contains("failed to run `git log`")));

    // Non-UTF-8 stdout, malformed records missing `\x1f`, and non-hex SHAs fail closed.
    let utf8_err = parse_non_merge_commits_stdout(vec![0xff, 0xfe], "HEAD~1..HEAD");
    assert!(utf8_err.as_ref().is_err_and(|m| m.contains("was not valid UTF-8")));
    let malformed_err = parse_non_merge_commits_stdout(b"deadbeef-no-sep\0".to_vec(), "HEAD");
    assert!(malformed_err.as_ref().is_err_and(|m| m.contains("malformed `git log` record")));
    let bad_sha_err = parse_non_merge_commits_stdout(b"not-hex\x1fAdd x\0".to_vec(), "HEAD");
    assert!(bad_sha_err.as_ref().is_err_and(|m| m.contains("malformed `git log` commit SHA")));

    // Direct helper error paths for shallow check, rev-parse, peel, log, and parent timestamp lookup.
    let non_git = CommitTempDir::new("not-a-git-repo")?;
    assert!(ensure_not_shallow_with(&non_git.path, OsStr::new("git")).is_err());
    assert!(ensure_not_shallow_with(&dir.path, missing_git).is_err());
    assert!(peel_commit_sha_with(&dir.path, "no-such-ref", OsStr::new("git")).is_err());
    assert!(peel_commit_sha_with(&dir.path, "HEAD", missing_git).is_err());
    assert!(resolve_candidate_range_with(&dir.path, "no-such-ref", OsStr::new("git")).is_err());
    assert!(resolve_candidate_range_with(&dir.path, "HEAD", missing_git).is_err());
    assert!(
        read_candidate_commits_with(
            &dir.path,
            &["deadbeefdeadbeef".to_owned()],
            "bad",
            OsStr::new("git")
        )
        .is_err()
    );
    assert!(
        read_candidate_commits_with(&dir.path, &["HEAD".to_owned()], "HEAD", missing_git).is_err()
    );
    assert!(read_commit_timestamp_with(&dir.path, "deadbeefdeadbeef", OsStr::new("git")).is_err());
    assert!(read_commit_timestamp_with(&dir.path, &baseline, missing_git).is_err());

    Ok(())
}

#[test]
fn parses_candidate_git_outputs_and_rejects_malformed_fields() -> Result<(), String> {
    assert_eq!(parse_is_shallow_output("true\n"), Ok(true));
    assert_eq!(parse_is_shallow_output("false\n"), Ok(false));
    assert!(parse_is_shallow_output("maybe").is_err());
    assert_eq!(parse_resolved_commit_sha("deadbeef\n", "HEAD"), Ok("deadbeef".to_owned()));
    assert!(parse_resolved_commit_sha("not-hex", "HEAD").is_err());

    assert_eq!(
        parse_resolved_rev_args("\n11111111\n^00000000\n", "a..b"),
        Ok(ResolvedCandidateRange {
            rev_args: vec!["11111111".to_owned(), "^00000000".to_owned()],
            excluded_base: Some("00000000".to_owned()),
        })
    );
    assert_eq!(
        parse_resolved_rev_args("11111111\n^00000000\n^22222222\n", "m^!"),
        Ok(ResolvedCandidateRange {
            rev_args: vec!["11111111".to_owned(), "^00000000".to_owned(), "^22222222".to_owned()],
            excluded_base: None,
        })
    );
    assert!(parse_resolved_rev_args("   \n", "empty").is_err());
    assert!(parse_resolved_rev_args("not-hex\n", "bad").is_err());
    assert!(parse_resolved_rev_args("^not-hex\n", "bad").is_err());

    assert_eq!(parse_candidate_commits_stdout(Vec::new(), "a..b"), Ok(Vec::new()));
    let valid_records =
        b"\x0011111111\x1f00000000\x1f1000\x1fAdd one\n\nTask: T-LIVE\x0022222222\x1f00000000 11111111\x1f1001\x1fMerge a into b\n\nTask: T-LIVE\x00";
    let parsed = parse_candidate_commits_stdout(valid_records.to_vec(), "a..b")?;
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].parents, vec!["00000000".to_owned()]);
    assert_eq!(parsed[1].parents, vec!["00000000".to_owned(), "11111111".to_owned()]);
    assert_eq!(parsed[1].committer_timestamp, 1001);

    for (raw, needle) in [
        (vec![0xff, 0xfe], "was not valid UTF-8"),
        (b"\x1fparent\x1f100\x1fmsg\0".to_vec(), "malformed `git log` record"),
        (b"not-hex\x1fparent\x1f100\x1fmsg\0".to_vec(), "malformed `git log` record"),
        (b"deadbeef\0".to_vec(), "malformed `git log` parents"),
        (b"deadbeef\x1fparent\0".to_vec(), "malformed `git log` timestamp"),
        (b"deadbeef\x1fparent\x1f100\0".to_vec(), "malformed `git log` message"),
        (b"deadbeef\x1fparent\x1fnot-an-int\x1fmsg\0".to_vec(), "invalid committer timestamp"),
    ] {
        let err = parse_candidate_commits_stdout(raw, "a..b")
            .err()
            .ok_or_else(|| format!("expected `{needle}` parse error"))?;
        assert!(err.contains(needle), "expected `{needle}` in `{err}`");
    }

    Ok(())
}

#[test]
fn accepts_valid_candidate_commit_and_merge_messages() -> Result<(), String> {
    let ids = sample_task_ids()?;

    // Direct boundary tests for `is_canonical_merge_subject`.
    assert!(is_canonical_merge_subject("Merge feat onto main"));
    assert!(is_canonical_merge_subject("Merge origin/main into feat"));
    assert!(!is_canonical_merge_subject("Add feat"));
    assert!(!is_canonical_merge_subject("Merge"));
    assert!(!is_canonical_merge_subject("Merge  onto main"));
    assert!(!is_canonical_merge_subject("Merge \t onto main"));
    assert!(!is_canonical_merge_subject("Merge feat from main"));
    assert!(!is_canonical_merge_subject("Merge feat onto "));
    assert!(!is_canonical_merge_subject("Merge feat onto \tmain"));
    assert!(!is_canonical_merge_subject("Merge feat onto main."));
    assert!(!is_canonical_merge_subject("Merge feat onto main extra"));

    // Ordinary CRLF line endings are accepted cleanly.
    assert_eq!(
        validate_candidate_commit_message(
            "12345678",
            false,
            "Add crlf support\r\n\r\nTask: T-TASK-ONE\r\n",
            &ids
        ),
        Ok(())
    );

    // Valid candidate commit: exact 72-byte subject & body, valid `- <Verb> <reason>.` bullets,
    // long trailer (> 72 bytes allowed), folded trailer continuation starting with `-` allowed,
    // and trailing empty lines allowed.
    let subject_72 = format!("Add {}", "a".repeat(68));
    let body_72 = "b".repeat(72);
    let long_trailer = format!("Reviewed-by: {}", "r".repeat(80));
    let valid_candidate = format!(
        "{subject_72}\n\n{body_72}\n- Add parser check.\n* Fix edge case.\n\n{long_trailer}\n - folded bullet metadata\nTask: T-TASK-ONE\n\n"
    );
    assert_eq!(
        validate_candidate_commit_message("12345678", false, &valid_candidate, &ids),
        Ok(())
    );

    // Valid merge commits (`onto` and `into`) with Task trailer.
    assert_eq!(
        validate_candidate_commit_message(
            "12345678",
            true,
            "Merge feature onto main\n\nTask: T-TASK-ONE\n",
            &ids
        ),
        Ok(())
    );
    assert_eq!(
        validate_candidate_commit_message(
            "12345678",
            true,
            "Merge origin/main into feature\n\nTask: T-TASK-ONE\n",
            &ids
        ),
        Ok(())
    );
    Ok(())
}

#[test]
fn rejects_invalid_candidate_subjects_and_whitespace() -> Result<(), String> {
    let ids = sample_task_ids()?;
    for (label, msg, needle) in [
        ("empty message", "", "empty commit message"),
        ("empty subject before newline", "\n\nTask: T-TASK-ONE\n", "empty or indented subject"),
        ("indented subject", " Add indented\n\nTask: T-TASK-ONE\n", "empty or indented subject"),
        (
            "trailing whitespace on subject",
            "Add subject \n\nTask: T-TASK-ONE\n",
            "trailing whitespace",
        ),
        (
            "trailing whitespace on trailer",
            "Add subject\n\nTask: T-TASK-ONE \n",
            "trailing whitespace",
        ),
        (
            "trailing blank line with spaces",
            "Add subject\n\nTask: T-TASK-ONE\n   \n",
            "trailing whitespace",
        ),
        (
            "doubled carriage return before newline",
            "Add subject\r\r\n\r\nTask: T-TASK-ONE\r\n",
            "trailing whitespace",
        ),
        (
            "embedded record separator in trailer",
            "Add subject\n\nTask: T-TASK-ONE\x1e\n",
            "invalid `Task:` trailer value",
        ),
        (
            "trailing period on non-merge subject",
            "Add trailing period.\n\nTask: T-TASK-ONE\n",
            "trailing period",
        ),
        ("compound and in subject", "Add foo and bar\n\nTask: T-TASK-ONE\n", "compound `and`/`or`"),
        (
            "compound or with punctuation/case",
            "Add foo, (OR) bar\n\nTask: T-TASK-ONE\n",
            "compound `and`/`or`",
        ),
        (
            "compound and/or token",
            "Add parser and/or lexer\n\nTask: T-TASK-ONE\n",
            "compound `and`/`or`",
        ),
        (
            "compound em-dash conjunction",
            "Add parser\u{2014}and fix lexer\n\nTask: T-TASK-ONE\n",
            "compound `and`/`or`",
        ),
        ("missing blank separator line", "Add subject\nTask: T-TASK-ONE\n", "blank line"),
        ("missing Task trailer on single line", "Add subject\n", "missing a required `Task: <ID>`"),
    ] {
        let err = validate_candidate_commit_message("deadbeef", false, msg, &ids)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail candidate validation"))?;
        assert!(err.contains(needle), "case `{label}` expected `{needle}`, got: {err}");
    }
    Ok(())
}

#[test]
fn rejects_invalid_candidate_widths_labels_bullets_and_merges() -> Result<(), String> {
    let ids = sample_task_ids()?;
    let subject_73 = format!("Add {}", "a".repeat(69));
    let body_73 = "b".repeat(73);
    for (label, is_merge, msg, needle) in [
        (
            "subject 73 bytes",
            false,
            format!("{subject_73}\n\nTask: T-TASK-ONE\n"),
            "exceeds 72 bytes",
        ),
        (
            "body 73 bytes",
            false,
            format!("Add subject\n\n{body_73}\n\nTask: T-TASK-ONE\n"),
            "exceeds 72 bytes",
        ),
        (
            "What label in body",
            false,
            "Add subject\n\nWhat: summary\n\nTask: T-TASK-ONE\n".to_owned(),
            "forbidden `What:`/`Why:`/`How:`",
        ),
        (
            "Why label in trailer",
            false,
            "Add subject\n\nWhy: reason\nTask: T-TASK-ONE\n".to_owned(),
            "forbidden `What:`/`Why:`/`How:`",
        ),
        (
            "How label in body",
            false,
            "Add subject\n\nHow: details\n\nTask: T-TASK-ONE\n".to_owned(),
            "forbidden `What:`/`Why:`/`How:`",
        ),
        (
            "bare dash bullet",
            false,
            "Add subject\n\n-\n\nTask: T-TASK-ONE\n".to_owned(),
            "bullet must follow",
        ),
        (
            "bullet missing space",
            false,
            "Add subject\n\n-Add missing space.\n\nTask: T-TASK-ONE\n".to_owned(),
            "bullet must follow",
        ),
        (
            "bullet missing summary word",
            false,
            "Add subject\n\n- Add.\n\nTask: T-TASK-ONE\n".to_owned(),
            "bullet must follow",
        ),
        (
            "bullet non-atomic verb",
            false,
            "Add subject\n\n- Update parser.\n\nTask: T-TASK-ONE\n".to_owned(),
            "bullet must follow",
        ),
        (
            "bullet missing trailing period",
            false,
            "Add subject\n\n- Add parser\n\nTask: T-TASK-ONE\n".to_owned(),
            "bullet must follow",
        ),
        (
            "bullet empty reason before period",
            false,
            "Add subject\n\n- Add .\n\nTask: T-TASK-ONE\n".to_owned(),
            "bullet must follow",
        ),
        (
            "non-canonical merge subject",
            true,
            "Merge branch 'feat'\n\nTask: T-TASK-ONE\n".to_owned(),
            "Merge <source> onto|into <target>",
        ),
        (
            "merge subject with trailing period",
            true,
            "Merge feat onto main.\n\nTask: T-TASK-ONE\n".to_owned(),
            "Merge <source> onto|into <target>",
        ),
        (
            "merge commit missing Task trailer",
            true,
            "Merge feat onto main\n".to_owned(),
            "missing a required `Task: <ID>`",
        ),
    ] {
        let err = validate_candidate_commit_message("deadbeef", is_merge, &msg, &ids)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail candidate validation"))?;
        assert!(err.contains(needle), "case `{label}` expected `{needle}`, got: {err}");
    }
    Ok(())
}

#[test]
fn enforces_strictly_monotonic_candidate_committer_timestamps() -> Result<(), String> {
    let ids = sample_task_ids()?;
    let c1 = CommitRecord {
        sha: "11111111".to_owned(),
        parents: vec!["00000000".to_owned()],
        committer_timestamp: 1000,
        message: "Add first\n\nTask: T-TASK-ONE\n".to_owned(),
    };
    let c2_ok = CommitRecord {
        sha: "22222222".to_owned(),
        parents: vec!["11111111".to_owned()],
        committer_timestamp: 1001,
        message: "Add second\n\nTask: T-TASK-ONE\n".to_owned(),
    };
    // Excluded base parent skips lookup; external non-base parent uses lookup.
    let mut no_lookup = |_: &str| Err("unexpected lookup".to_owned());
    assert_eq!(
        validate_candidate_commits_with(
            &[c1.clone(), c2_ok.clone()],
            Some("00000000"),
            &ids,
            &mut no_lookup,
        ),
        Ok(())
    );
    let mut ok_lookup = |_: &str| Ok(999);
    assert_eq!(
        validate_candidate_commits_with(
            &[c1.clone(), c2_ok],
            Some("99999999"),
            &ids,
            &mut ok_lookup,
        ),
        Ok(())
    );
    let mut err_lookup = |_: &str| Err("lookup failed".to_owned());
    assert!(
        validate_candidate_commits_with(
            std::slice::from_ref(&c1),
            Some("99999999"),
            &ids,
            &mut err_lookup,
        )
        .is_err()
    );

    for (label, ts) in [("equal", 1000), ("decreasing", 999)] {
        let c2_bad = CommitRecord {
            sha: "22222222".to_owned(),
            parents: vec!["11111111".to_owned()],
            committer_timestamp: ts,
            message: "Add second\n\nTask: T-TASK-ONE\n".to_owned(),
        };
        let mut zero_lookup = |_: &str| Ok(0);
        let err = validate_candidate_commits_with(
            &[c1.clone(), c2_bad],
            Some("00000000"),
            &ids,
            &mut zero_lookup,
        )
        .err()
        .ok_or_else(|| format!("expected {label} timestamp to fail"))?;
        assert!(err.contains("not strictly greater"), "{label}: {err}");
    }
    Ok(())
}

#[test]
fn runs_candidate_mode_on_real_git_repo_for_valid_and_failing_ranges() -> Result<(), String> {
    let dir = CommitTempDir::new("git-candidate")?;
    run_git_ok(&dir.path, &["init", "--quiet"])?;
    run_git_ok(&dir.path, &["config", "user.email", "test@example.com"])?;
    run_git_ok(&dir.path, &["config", "user.name", "Test User"])?;

    dir.write("plan.yaml", "tasks:\n- id: T-TASK-ONE\n  status: pending\n")?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700000000 +0000"), ("GIT_COMMITTER_DATE", "1700000000 +0000")],
        &["commit", "--quiet", "-m", "Historical base commit"],
    )?;
    let baseline = run_git(&dir.path, &["rev-parse", "HEAD"])?;

    run_git_ok(&dir.path, &["checkout", "--quiet", "-b", "feature"])?;
    dir.write("a.txt", "1\n")?;
    run_git_ok(&dir.path, &["add", "a.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700000010 +0000"), ("GIT_COMMITTER_DATE", "1700000010 +0000")],
        &["commit", "--quiet", "-m", "Add first change\n\n- Add a.txt.\n\nTask: T-TASK-ONE"],
    )?;
    run_git_ok(&dir.path, &["checkout", "--quiet", "-"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700000020 +0000"), ("GIT_COMMITTER_DATE", "1700000020 +0000")],
        &[
            "merge",
            "--quiet",
            "--no-ff",
            "feature",
            "-m",
            "Merge feature into main\n\nTask: T-TASK-ONE",
        ],
    )?;

    let range_arg = format!("{baseline}..HEAD");
    let args = vec!["--candidate".to_owned(), range_arg];
    assert_eq!(run_with_baseline(&dir.path, &args, &baseline), Ok(2));
    assert_eq!(run_and_print_with(&dir.path, &args, &baseline, OsStr::new("git")), Ok(()));

    // Swapped / empty candidate range and pathspec-like argument fail closed.
    let empty_err = run_with_baseline(
        &dir.path,
        &["--candidate".to_owned(), "HEAD..HEAD".to_owned()],
        &baseline,
    )
    .err()
    .ok_or_else(|| "expected empty candidate range to fail".to_owned())?;
    assert!(empty_err.contains("matched 0 commits"));
    let pathspec_err = run_with_baseline(
        &dir.path,
        &["--candidate".to_owned(), "plan.yaml".to_owned()],
        &baseline,
    )
    .err()
    .ok_or_else(|| "expected pathspec argument to fail".to_owned())?;
    assert!(pathspec_err.contains("`git rev-parse --revs-only` failed"));
    assert_eq!(
        run_with_baseline(&dir.path, &["--candidate".to_owned(), "HEAD^-".to_owned()], &baseline),
        Ok(2)
    );

    // Non-monotonic commit timestamp fails candidate mode end-to-end.
    dir.write("b.txt", "2\n")?;
    run_git_ok(&dir.path, &["add", "b.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700000020 +0000"), ("GIT_COMMITTER_DATE", "1700000020 +0000")],
        &["commit", "--quiet", "-m", "Add duplicate timestamp\n\nTask: T-TASK-ONE"],
    )?;
    let ts_err = run_with_baseline(&dir.path, &args, &baseline)
        .err()
        .ok_or_else(|| "expected non-monotonic timestamp to fail".to_owned())?;
    assert!(ts_err.contains("not strictly greater"));

    // Invalid base ref and missing git binary fail closed.
    let bad_base = run_with_baseline(
        &dir.path,
        &["--candidate".to_owned(), "no-such-ref..HEAD".to_owned()],
        &baseline,
    );
    assert!(bad_base.as_ref().is_err_and(|m| m.contains("`git rev-parse --revs-only` failed")));
    let missing_git = OsStr::new("/nonexistent/symbiote-missing-git");
    let spawn_err = run_with_baseline_and_git(&dir.path, &args, &baseline, missing_git);
    assert!(
        spawn_err
            .as_ref()
            .is_err_and(|m| m.contains("failed to run `git rev-parse --is-shallow-repository`"))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn propagates_git_log_and_parse_failures_from_candidate_helpers() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = CommitTempDir::new("git-log-fail-stub")?;
    run_git_ok(&dir.path, &["init", "--quiet"])?;
    run_git_ok(&dir.path, &["config", "user.email", "test@example.com"])?;
    run_git_ok(&dir.path, &["config", "user.name", "Test User"])?;
    dir.write("plan.yaml", "tasks:\n- id: T-TASK-ONE\n  status: pending\n")?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    run_git_ok(&dir.path, &["commit", "--quiet", "-m", "Add base\n\nTask: T-TASK-ONE"])?;
    let base = run_git(&dir.path, &["rev-parse", "HEAD"])?;

    let write_stub = |name: &str, body: &str| -> Result<PathBuf, String> {
        let path = dir.path.join(name);
        fs::write(&path, body).map_err(|err| format!("write stub: {err}"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("chmod stub: {err}"))?;
        Ok(path)
    };
    let log_stub = write_stub(
        "fake-git-log",
        "#!/bin/sh\ncase \"$*\" in *\" log \"*) echo boom >&2; exit 1;; esac\nexec git \"$@\"\n",
    )?;
    let log_fail = run_with_baseline_and_git(
        &dir.path,
        &["--candidate".to_owned(), "HEAD".to_owned()],
        &base,
        log_stub.as_os_str(),
    );
    assert!(log_fail.as_ref().is_err_and(|m| m.contains("`git log` failed")));

    let shallow_stub = write_stub("fake-git-shallow", "#!/bin/sh\necho maybe\n")?;
    assert!(ensure_not_shallow_with(&dir.path, shallow_stub.as_os_str()).is_err());

    let revs_stub = write_stub("fake-git-revs", "#!/bin/sh\necho not-hex\n")?;
    assert!(resolve_candidate_range_with(&dir.path, "HEAD", revs_stub.as_os_str()).is_err());

    let base_sha = crate::domain::FullGitSha::try_new(base).map_err(|e| e.to_string())?;
    let missing_git = OsStr::new("/nonexistent/symbiote-missing-git");
    assert!(
        super::load_plan_task_ids_from_git_commit_strict(&dir.path, &base_sha, missing_git)
            .is_err()
    );

    let ls_tree_fail = write_stub(
        "fake-git-ls-tree-fail",
        "#!/bin/sh\ncase \"$*\" in *\"ls-tree\"*) echo lsfail >&2; exit 1;; esac\nexec git \"$@\"\n",
    )?;
    assert!(
        super::load_plan_task_ids_from_git_commit_strict(
            &dir.path,
            &base_sha,
            ls_tree_fail.as_os_str(),
        )
        .is_err()
    );

    dir.write("docs/plan-archive.yaml", "tasks: [broken\n")?;
    run_git_ok(&dir.path, &["add", "docs/plan-archive.yaml"])?;
    run_git_ok(&dir.path, &["commit", "--quiet", "-m", "Add broken archive\n\nTask: T-TASK-ONE"])?;
    let bad_arch_sha =
        crate::domain::FullGitSha::try_new(run_git(&dir.path, &["rev-parse", "HEAD"])?)
            .map_err(|e| e.to_string())?;
    assert!(
        super::load_plan_task_ids_from_git_commit_strict(
            &dir.path,
            &bad_arch_sha,
            OsStr::new("git"),
        )
        .is_err()
    );

    dir.write("plan.yaml", "tasks: [broken\n")?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    run_git_ok(&dir.path, &["commit", "--quiet", "-m", "Add broken plan\n\nTask: T-TASK-ONE"])?;
    let bad_plan_sha =
        crate::domain::FullGitSha::try_new(run_git(&dir.path, &["rev-parse", "HEAD"])?)
            .map_err(|e| e.to_string())?;
    assert!(
        super::load_plan_task_ids_from_git_commit_strict(
            &dir.path,
            &bad_plan_sha,
            OsStr::new("git"),
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn peels_annotated_base_tags_and_rejects_non_commit_exclusions() -> Result<(), String> {
    let dir = CommitTempDir::new("git-annotated-tag")?;
    run_git_ok(&dir.path, &["init", "--quiet"])?;
    run_git_ok(&dir.path, &["config", "user.email", "test@example.com"])?;
    run_git_ok(&dir.path, &["config", "user.name", "Test User"])?;
    dir.write("plan.yaml", "tasks:\n- id: T-TASK-ONE\n  status: pending\n")?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700000000 +0000"), ("GIT_COMMITTER_DATE", "1700000000 +0000")],
        &["commit", "--quiet", "-m", "Add base\n\nTask: T-TASK-ONE"],
    )?;
    let baseline = run_git(&dir.path, &["rev-parse", "HEAD"])?;
    run_git_ok(&dir.path, &["tag", "-a", "v0", "-m", "base tag", &baseline])?;
    dir.write("t.txt", "t\n")?;
    run_git_ok(&dir.path, &["add", "t.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700000000 +0000"), ("GIT_COMMITTER_DATE", "1700000000 +0000")],
        &["commit", "--quiet", "-m", "Add same-second tagged child\n\nTask: T-TASK-ONE"],
    )?;
    assert_eq!(
        run_with_baseline(&dir.path, &["--candidate".to_owned(), "v0..HEAD".to_owned()], &baseline),
        Ok(1)
    );
    let blob_oid = run_git(&dir.path, &["rev-parse", "HEAD:plan.yaml"])?;
    assert!(
        resolve_candidate_range_with(&dir.path, &format!("^{blob_oid}"), OsStr::new("git"))
            .is_err()
    );
    Ok(())
}

#[test]
fn resists_replace_refs_grafts_encoding_overrides_and_shallow_clones() -> Result<(), String> {
    let dir = CommitTempDir::new("git-hardening")?;
    run_git_ok(&dir.path, &["init", "--quiet"])?;
    run_git_ok(&dir.path, &["config", "user.email", "test@example.com"])?;
    run_git_ok(&dir.path, &["config", "user.name", "Test User"])?;
    run_git_ok(&dir.path, &["config", "i18n.logOutputEncoding", "ISO-8859-1"])?;

    dir.write("plan.yaml", "tasks:\n- id: T-TASK-ONE\n  status: pending\n")?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700001000 +0000"), ("GIT_COMMITTER_DATE", "1700001000 +0000")],
        &["commit", "--quiet", "-m", "Add base\n\nTask: T-TASK-ONE"],
    )?;
    let base = run_git(&dir.path, &["rev-parse", "HEAD"])?;

    // UTF-8 non-ASCII message succeeds even with `i18n.logOutputEncoding=ISO-8859-1`.
    dir.write("u.txt", "u\n")?;
    run_git_ok(&dir.path, &["add", "u.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700001010 +0000"), ("GIT_COMMITTER_DATE", "1700001010 +0000")],
        &["commit", "--quiet", "-m", "Add M\u{00fc}ller check\n\nTask: T-TASK-ONE"],
    )?;
    let utf8_sha = run_git(&dir.path, &["rev-parse", "HEAD"])?;
    assert_eq!(
        run_with_baseline(
            &dir.path,
            &["--candidate".to_owned(), format!("{base}..{utf8_sha}")],
            &base
        ),
        Ok(1)
    );

    // Local `refs/replace/*` cannot disguise a bad `[WIP]` commit.
    dir.write("bad.txt", "bad\n")?;
    run_git_ok(&dir.path, &["add", "bad.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700001020 +0000"), ("GIT_COMMITTER_DATE", "1700001020 +0000")],
        &["commit", "--quiet", "-m", "[WIP] junk"],
    )?;
    let bad_sha = run_git(&dir.path, &["rev-parse", "HEAD"])?;
    let tree = run_git(&dir.path, &["rev-parse", "HEAD^{tree}"])?;
    let fake_good = run_git_env(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700001020 +0000"), ("GIT_COMMITTER_DATE", "1700001020 +0000")],
        &["commit-tree", &tree, "-p", &utf8_sha, "-m", "Add disguised\n\nTask: T-TASK-ONE"],
    )?;
    run_git_ok(&dir.path, &["replace", &bad_sha, &fake_good])?;
    let rep_err = run_with_baseline(
        &dir.path,
        &["--candidate".to_owned(), format!("{utf8_sha}..{bad_sha}")],
        &base,
    )
    .err()
    .ok_or_else(|| "expected replace ref to be ignored".to_owned())?;
    assert!(rep_err.contains("[WIP]"), "got: {rep_err}");

    // `.git/info/grafts` cannot erase an equal-timestamp parent.
    run_git_ok(&dir.path, &["checkout", "--quiet", "-b", "graft-test", &utf8_sha])?;
    dir.write("g.txt", "g\n")?;
    run_git_ok(&dir.path, &["add", "g.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700001010 +0000"), ("GIT_COMMITTER_DATE", "1700001010 +0000")],
        &["commit", "--quiet", "-m", "Add equal ts\n\nTask: T-TASK-ONE"],
    )?;
    let eq_sha = run_git(&dir.path, &["rev-parse", "HEAD"])?;
    dir.write(".git/info/grafts", &format!("{eq_sha}\n"))?;
    let graft_err = run_with_baseline(
        &dir.path,
        &["--candidate".to_owned(), format!("{base}..{eq_sha}")],
        &base,
    )
    .err()
    .ok_or_else(|| "expected graft file to be ignored".to_owned())?;
    assert!(graft_err.contains("not strictly greater"), "got: {graft_err}");

    // Shallow clone fails closed in candidate mode.
    let shallow_parent = CommitTempDir::new("git-shallow-clone")?;
    let shallow_dir = shallow_parent.path.join("clone");
    let src_url = format!("file://{}", dir.path.display());
    run_git_ok(
        &shallow_parent.path,
        &["clone", "--quiet", "--depth=1", &src_url, &shallow_dir.to_string_lossy()],
    )?;
    let shallow_err =
        run_with_baseline(&shallow_dir, &["--candidate".to_owned(), "HEAD".to_owned()], &base)
            .err()
            .ok_or_else(|| "expected shallow repo to fail candidate mode".to_owned())?;
    assert!(shallow_err.contains("shallow repository"), "got: {shallow_err}");

    Ok(())
}

#[test]
fn checks_external_non_base_parent_timestamps_when_base_moves_after_fork() -> Result<(), String> {
    let dir = CommitTempDir::new("git-moved-base")?;
    run_git_ok(&dir.path, &["init", "--quiet"])?;
    run_git_ok(&dir.path, &["config", "user.email", "test@example.com"])?;
    run_git_ok(&dir.path, &["config", "user.name", "Test User"])?;

    dir.write("plan.yaml", "tasks:\n- id: T-TASK-ONE\n  status: pending\n")?;
    run_git_ok(&dir.path, &["add", "plan.yaml"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700001000 +0000"), ("GIT_COMMITTER_DATE", "1700001000 +0000")],
        &["commit", "--quiet", "-m", "Add m0\n\nTask: T-TASK-ONE"],
    )?;
    let m0 = run_git(&dir.path, &["rev-parse", "HEAD"])?;

    // Advance main to M1 so M0 is no longer the resolved base endpoint.
    dir.write("m1.txt", "m1\n")?;
    run_git_ok(&dir.path, &["add", "m1.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700001100 +0000"), ("GIT_COMMITTER_DATE", "1700001100 +0000")],
        &["commit", "--quiet", "-m", "Add m1\n\nTask: T-TASK-ONE"],
    )?;
    let m1 = run_git(&dir.path, &["rev-parse", "HEAD"])?;

    // Fork feature from M0 with timestamp <= M0 (1700000900): must be rejected against M1..HEAD.
    run_git_ok(&dir.path, &["checkout", "--quiet", "-b", "stale-feat", &m0])?;
    dir.write("f1.txt", "f1\n")?;
    run_git_ok(&dir.path, &["add", "f1.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700000900 +0000"), ("GIT_COMMITTER_DATE", "1700000900 +0000")],
        &["commit", "--quiet", "-m", "Add stale feature\n\nTask: T-TASK-ONE"],
    )?;
    let range = format!("{m1}..HEAD");
    let err = run_with_baseline(&dir.path, &["--candidate".to_owned(), range], &m0)
        .err()
        .ok_or_else(|| "expected stale feature parent timestamp to fail".to_owned())?;
    assert!(err.contains("not strictly greater"), "got: {err}");

    // Fork clean feature from M0 with timestamp > M0 (1700001050): must pass against M1..HEAD.
    run_git_ok(&dir.path, &["checkout", "--quiet", "-b", "good-feat", &m0])?;
    dir.write("f2.txt", "f2\n")?;
    run_git_ok(&dir.path, &["add", "f2.txt"])?;
    run_git_env_ok(
        &dir.path,
        &[("GIT_AUTHOR_DATE", "1700001050 +0000"), ("GIT_COMMITTER_DATE", "1700001050 +0000")],
        &["commit", "--quiet", "-m", "Add fresh feature\n\nTask: T-TASK-ONE"],
    )?;
    assert_eq!(
        run_with_baseline(&dir.path, &["--candidate".to_owned(), format!("{m1}..HEAD")], &m0),
        Ok(1)
    );
    Ok(())
}
