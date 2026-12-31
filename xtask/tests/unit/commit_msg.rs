use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
    CommitRangeSpec, DEFAULT_COMMIT_MSG_BASELINE, load_task_ids_from_manifest, parse_commit_range,
    parse_non_merge_commits_stdout, run_and_print_with, run_with_baseline,
    run_with_baseline_and_git, validate_commit_message,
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

fn run_git_ok(dir: &Path, args: &[&str]) -> Result<(), String> {
    run_git(dir, args).map(|_| ())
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
    assert!(parse_commit_range(&["--unknown".to_owned()]).is_err());
    assert!(parse_commit_range(&["   ".to_owned()]).is_err());
    assert!(parse_commit_range(&["a..b".to_owned(), "c..d".to_owned()]).is_err());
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

    // Non-UTF-8 stdout and malformed records missing `\x1f` fail closed.
    let utf8_err = parse_non_merge_commits_stdout(vec![0xff, 0xfe], "HEAD~1..HEAD");
    assert!(utf8_err.as_ref().is_err_and(|m| m.contains("was not valid UTF-8")));
    let malformed_err = parse_non_merge_commits_stdout(b"deadbeef-no-sep\x1e".to_vec(), "HEAD");
    assert!(malformed_err.as_ref().is_err_and(|m| m.contains("malformed `git log` record")));

    Ok(())
}
