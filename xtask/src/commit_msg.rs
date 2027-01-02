//! Commit-message subject, body, timestamp, and `Task:` trailer verification gate
//! for `cargo xtask commit-msg [<RANGE> | --candidate <RANGE>]`.
//!
//! Separates two audit modes:
//! - **Archive mode** (default, `DEFAULT_COMMIT_MSG_BASELINE..HEAD` or explicit `<RANGE>`):
//!   audits historical non-merge commits for closed `atomic-changes` verb prefixes,
//!   absence of `[WIP]` / autosquash prefixes, and valid `Task: <ID>` trailers.
//! - **Candidate mode** (`--candidate <RANGE>`): ports the stricter `git-review`
//!   admission checks onto a candidate branch range — 72-byte subject/body line wrap,
//!   blank separator line, no trailing whitespace, no trailing subject period, no
//!   compound `and`/`or` subjects, no `What:`/`Why:`/`How:` labels, valid canonical
//!   action-line bullets (`- <Verb> ... .`), canonical merge-commit subjects
//!   (`Merge <source> onto|into <target>`) with `Task:` trailers, and strictly
//!   monotonic committer timestamps across candidate parents.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;
use yaml_rust2::{Yaml, YamlLoader};

use crate::domain::{AtomicCommitVerb, FullGitSha, GateKind, TaskId};
use crate::runner::NullStdinCommand;

/// Pinned baseline commit SHA (`d766ad76`) after which every non-merge commit
/// on `HEAD` must carry a valid `Task: <ID>` trailer resolving to `plan.yaml`.
pub const DEFAULT_COMMIT_MSG_BASELINE: &str = "d766ad768055880047df9c80ed3cad02e8e84beb";

/// Maximum line width in bytes for non-trailer commit message lines in candidate mode.
const MAX_LINE_BYTES: usize = 72;

// Anchored RFC822-style git trailer matcher (`Key: value` with bounded key length).
static GIT_TRAILER_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^([A-Za-z][A-Za-z0-9-]{0,63}):[ \t]*(.*)$")
        .expect("GIT_TRAILER_LINE_RE must compile")
});

/// Audit strictness mode for `cargo xtask commit-msg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitAuditMode {
    /// Whole-history archive audit (non-merge commits only).
    Archive,
    /// Candidate-range admission audit (`git-review` format, merge, and timestamp checks).
    Candidate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommitRangeSpec {
    DefaultSinceBaseline,
    Explicit(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommitMsgConfig {
    mode: CommitAuditMode,
    range: CommitRangeSpec,
}

/// Parsed commit record read from `git log`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommitRecord {
    sha: String,
    parents: Vec<String>,
    committer_timestamp: i64,
    message: String,
}

fn parse_commit_msg_args(extra_args: &[String]) -> Result<CommitMsgConfig, String> {
    match extra_args {
        [] => Ok(CommitMsgConfig {
            mode: CommitAuditMode::Archive,
            range: CommitRangeSpec::DefaultSinceBaseline,
        }),
        [flag, raw] if flag == "--candidate" => {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('-') {
                Ok(CommitMsgConfig {
                    mode: CommitAuditMode::Candidate,
                    range: CommitRangeSpec::Explicit(trimmed.to_owned()),
                })
            } else {
                Err(format!(
                    "unsupported commit-msg arguments: `{}`; expected optional `<RANGE>` (defaults to `{}..HEAD`) or `--candidate <RANGE>`",
                    extra_args.join(" "),
                    &DEFAULT_COMMIT_MSG_BASELINE[..8],
                ))
            }
        }
        [raw] => {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('-') {
                Ok(CommitMsgConfig {
                    mode: CommitAuditMode::Archive,
                    range: CommitRangeSpec::Explicit(trimmed.to_owned()),
                })
            } else {
                Err(format!(
                    "unsupported commit-msg arguments: `{}`; expected optional `<RANGE>` (defaults to `{}..HEAD`) or `--candidate <RANGE>`",
                    extra_args.join(" "),
                    &DEFAULT_COMMIT_MSG_BASELINE[..8],
                ))
            }
        }
        _ => Err(format!(
            "unsupported commit-msg arguments: `{}`; expected optional `<RANGE>` (defaults to `{}..HEAD`) or `--candidate <RANGE>`",
            extra_args.join(" "),
            &DEFAULT_COMMIT_MSG_BASELINE[..8],
        )),
    }
}

#[cfg(test)]
fn parse_commit_range(extra_args: &[String]) -> Result<CommitRangeSpec, String> {
    parse_commit_msg_args(extra_args).map(|cfg| cfg.range)
}

/// Run `cargo xtask commit-msg [<RANGE> | --candidate <RANGE>]` against `repo_root`.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    run_and_print_with(repo_root, extra_args, DEFAULT_COMMIT_MSG_BASELINE, OsStr::new("git"))
}

fn run_git_output_bytes(
    repo_root: &Path,
    git_program: &OsStr,
    args: &[&str],
    context: &str,
) -> Result<Vec<u8>, String> {
    let out = git_command(repo_root, git_program).args(args).run_output(context)?;
    if !out.status.success() {
        return Err(format!("{context}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

fn read_git_blob_utf8(
    repo_root: &Path,
    git_program: &OsStr,
    tree_ref: &str,
    rel_path: &str,
) -> Result<String, String> {
    let spec = format!("{tree_ref}:{rel_path}");
    let bytes = run_git_output_bytes(
        repo_root,
        git_program,
        &["show", &spec],
        &format!("`git show {spec}` failed"),
    )?;
    String::from_utf8(bytes).map_err(|err| format!("`{spec}` is not valid UTF-8: {err}"))
}

fn load_plan_task_ids_from_git_commit_strict(
    repo_root: &Path,
    head: &FullGitSha,
    git_program: &OsStr,
) -> Result<BTreeSet<TaskId>, String> {
    let tree_ref = head.as_str();
    let plan_spec = format!("{tree_ref}:plan.yaml");
    let plan_yaml = read_git_blob_utf8(repo_root, git_program, tree_ref, "plan.yaml")?;
    let mut ids = BTreeSet::new();
    parse_task_ids_from_manifest(&plan_spec, &plan_yaml, &mut ids)?;
    let ls_bytes = run_git_output_bytes(
        repo_root,
        git_program,
        &["ls-tree", "--name-only", tree_ref, "--", PLAN_ARCHIVE_REL_PATH],
        &format!("`git ls-tree` failed for `{tree_ref}`"),
    )?;
    if !String::from_utf8_lossy(&ls_bytes).trim().is_empty() {
        let archive_spec = format!("{tree_ref}:{PLAN_ARCHIVE_REL_PATH}");
        let archive_yaml =
            read_git_blob_utf8(repo_root, git_program, tree_ref, PLAN_ARCHIVE_REL_PATH)?;
        parse_task_ids_from_manifest(&archive_spec, &archive_yaml, &mut ids)?;
    }
    Ok(ids)
}

/// Validate every commit in `base..head` using full `--candidate` admission rules
/// against the strictly UTF-8-decoded task IDs recorded in `<head>:plan.yaml`
/// (and optional `<head>:docs/plan-archive.yaml`), failing closed if the commit
/// range is empty.
pub(crate) fn validate_candidate_range(
    repo_root: &Path,
    base: &FullGitSha,
    head: &FullGitSha,
) -> Result<NonZeroUsize, String> {
    let rev_range = format!("{base}..{head}");
    let valid_task_ids =
        load_plan_task_ids_from_git_commit_strict(repo_root, head, OsStr::new("git"))?;
    run_candidate_range_with(repo_root, &rev_range, &valid_task_ids, OsStr::new("git"))
}

pub(crate) fn run_and_print_with(
    repo_root: &Path,
    extra_args: &[String],
    baseline_sha: &str,
    git_program: &OsStr,
) -> Result<(), String> {
    let config = parse_commit_msg_args(extra_args)?;
    let count = run_with_config_and_git(repo_root, &config, baseline_sha, git_program)?;
    let range_label = match config.range {
        CommitRangeSpec::DefaultSinceBaseline => {
            format!("{}..HEAD", short_commit_sha(baseline_sha))
        }
        CommitRangeSpec::Explicit(range) => range,
    };
    let mode_label = match config.mode {
        CommitAuditMode::Archive => "",
        CommitAuditMode::Candidate => " [candidate]",
    };
    println!(
        "commit-msg: verified {count} commit(s) in `{range_label}`{mode_label} against `plan.yaml`"
    );
    Ok(())
}

#[cfg(test)]
pub(crate) fn run_with_baseline(
    repo_root: &Path,
    extra_args: &[String],
    baseline_sha: &str,
) -> Result<usize, String> {
    run_with_baseline_and_git(repo_root, extra_args, baseline_sha, OsStr::new("git"))
}

#[cfg(test)]
pub(crate) fn run_with_baseline_and_git(
    repo_root: &Path,
    extra_args: &[String],
    baseline_sha: &str,
    git_program: &OsStr,
) -> Result<usize, String> {
    let config = parse_commit_msg_args(extra_args)?;
    run_with_config_and_git(repo_root, &config, baseline_sha, git_program)
}

fn run_with_config_and_git(
    repo_root: &Path,
    config: &CommitMsgConfig,
    baseline_sha: &str,
    git_program: &OsStr,
) -> Result<usize, String> {
    let valid_task_ids = load_plan_task_ids(repo_root)?;
    let rev_range = match &config.range {
        CommitRangeSpec::DefaultSinceBaseline => {
            ensure_baseline_is_ancestor_with(repo_root, baseline_sha, git_program)?;
            format!("{baseline_sha}..HEAD")
        }
        CommitRangeSpec::Explicit(range) => range.clone(),
    };

    match config.mode {
        CommitAuditMode::Archive => {
            let commits = read_non_merge_commits_with(repo_root, &rev_range, git_program)?;
            for (sha, raw_message) in &commits {
                validate_commit_message(sha, raw_message, &valid_task_ids)?;
            }
            Ok(commits.len())
        }
        CommitAuditMode::Candidate => {
            run_candidate_range_with(repo_root, &rev_range, &valid_task_ids, git_program)
                .map(NonZeroUsize::get)
        }
    }
}

fn run_candidate_range_with(
    repo_root: &Path,
    rev_range: &str,
    valid_task_ids: &BTreeSet<TaskId>,
    git_program: &OsStr,
) -> Result<NonZeroUsize, String> {
    ensure_not_shallow_with(repo_root, git_program)?;
    let resolved = resolve_candidate_range_with(repo_root, rev_range, git_program)?;
    let commits =
        read_candidate_commits_with(repo_root, &resolved.rev_args, rev_range, git_program)?;
    let Some(count) = NonZeroUsize::new(commits.len()) else {
        return Err(format!(
            "candidate range `{rev_range}` matched 0 commits; check range endpoints (expected `<base>..<head>`)"
        ));
    };
    let mut lookup_parent =
        |parent_sha: &str| read_commit_timestamp_with(repo_root, parent_sha, git_program);
    validate_candidate_commits_with(
        &commits,
        resolved.excluded_base.as_deref(),
        valid_task_ids,
        &mut lookup_parent,
    )?;
    Ok(count)
}

/// Repository-relative path to the optional archived completed-task manifest.
const PLAN_ARCHIVE_REL_PATH: &str = "docs/plan-archive.yaml";

pub(crate) fn parse_task_ids_from_manifest(
    label: &str,
    content: &str,
    ids: &mut BTreeSet<TaskId>,
) -> Result<(), String> {
    let docs = YamlLoader::load_from_str(content)
        .map_err(|err| format!("failed to parse YAML in `{label}`: {err}"))?;
    let Some(root) = docs.first().and_then(Yaml::as_hash) else {
        return Err(format!("expected top-level YAML mapping in `{label}`"));
    };
    let tasks_key = Yaml::String("tasks".to_owned());
    let Some(tasks) = root.get(&tasks_key).and_then(Yaml::as_vec) else {
        return Err(format!("missing `tasks:` sequence in `{label}`"));
    };

    let id_key = Yaml::String("id".to_owned());
    for (idx, item) in tasks.iter().enumerate() {
        let Some(map) = item.as_hash() else {
            return Err(format!("task entry #{idx} in `{label}` is not a YAML mapping"));
        };
        let Some(raw_id) = map.get(&id_key).and_then(Yaml::as_str) else {
            return Err(format!("task entry #{idx} in `{label}` is missing string `id`"));
        };
        let id = TaskId::try_new(raw_id.to_owned()).map_err(|err| {
            format!("task entry #{idx} in `{label}` has invalid or empty `id` `{raw_id}`: {err}")
        })?;
        ids.insert(id);
    }
    Ok(())
}

fn load_task_ids_from_manifest(path: &Path, ids: &mut BTreeSet<TaskId>) -> Result<(), String> {
    let content = fs::read_to_string(path)
        .map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
    parse_task_ids_from_manifest(&path.display().to_string(), &content, ids)
}

fn load_plan_task_ids(repo_root: &Path) -> Result<BTreeSet<TaskId>, String> {
    let plan_path = repo_root.join("plan.yaml");
    if !plan_path.is_file() {
        return Err(format!("missing plan manifest `{}`", plan_path.display()));
    }
    let mut ids = BTreeSet::new();
    load_task_ids_from_manifest(&plan_path, &mut ids)?;
    let archive_path = repo_root.join(PLAN_ARCHIVE_REL_PATH);
    if archive_path.is_file() {
        load_task_ids_from_manifest(&archive_path, &mut ids)?;
    }
    Ok(ids)
}

fn git_command(repo_root: &Path, git_program: &OsStr) -> NullStdinCommand {
    NullStdinCommand::new(git_program, GateKind::LocalHelper)
        .arg("-C")
        .arg(repo_root)
        .args(["-c", "advice.graftFileDeprecated=false"])
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
}

fn ensure_baseline_is_ancestor_with(
    repo_root: &Path,
    baseline_sha: &str,
    git_program: &OsStr,
) -> Result<(), String> {
    let status = git_command(repo_root, git_program)
        .args(["merge-base", "--is-ancestor", baseline_sha, "HEAD"])
        .run_status("failed to run `git merge-base --is-ancestor`")?;
    if !status.success() {
        return Err(format!(
            "baseline commit `{baseline_sha}` is not an ancestor of `HEAD` in `{}`; fetch full history (`fetch-depth: 0`) or pass an explicit revision `<RANGE>`",
            repo_root.display(),
        ));
    }
    Ok(())
}

fn is_hex_sha(raw: &str) -> bool {
    !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_commit_timestamp(raw: &str, sha: &str) -> Result<i64, String> {
    raw.trim().parse::<i64>().map_err(|err| {
        format!(
            "invalid committer timestamp `{}` for commit `{}`: {err}",
            raw.trim(),
            short_commit_sha(sha)
        )
    })
}

fn parse_is_shallow_output(raw: &str) -> Result<bool, String> {
    match raw.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!(
            "unexpected `git rev-parse --is-shallow-repository` output `{other}` (expected `true` or `false`)"
        )),
    }
}

fn ensure_not_shallow_with(repo_root: &Path, git_program: &OsStr) -> Result<(), String> {
    let output = git_command(repo_root, git_program)
        .args(["rev-parse", "--is-shallow-repository"])
        .run_output("failed to run `git rev-parse --is-shallow-repository`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git rev-parse --is-shallow-repository` failed: {}", stderr.trim()));
    }
    if parse_is_shallow_output(&String::from_utf8_lossy(&output.stdout))? {
        return Err(format!(
            "refusing candidate commit-msg audit on shallow repository `{}`; fetch full history (`fetch-depth: 0`) first",
            repo_root.display()
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedCandidateRange {
    rev_args: Vec<String>,
    excluded_base: Option<String>,
}

fn parse_resolved_rev_args(raw: &str, rev_range: &str) -> Result<ResolvedCandidateRange, String> {
    let mut rev_args = Vec::new();
    let mut excluded = Vec::new();
    for line in raw.lines() {
        let token = line.trim();
        if token.is_empty() {
            continue;
        }
        if let Some(oid) = token.strip_prefix('^') {
            if !is_hex_sha(oid) {
                return Err(format!(
                    "invalid excluded revision `{token}` resolved for `{rev_range}`"
                ));
            }
            excluded.push(oid.to_owned());
        } else if !is_hex_sha(token) {
            return Err(format!("invalid revision `{token}` resolved for `{rev_range}`"));
        }
        rev_args.push(token.to_owned());
    }
    if rev_args.is_empty() {
        return Err(format!("`git rev-parse --revs-only` resolved no revisions for `{rev_range}`"));
    }
    let excluded_base = if excluded.len() == 1 { excluded.pop() } else { None };
    Ok(ResolvedCandidateRange { rev_args, excluded_base })
}

fn parse_resolved_commit_sha(raw: &str, rev: &str) -> Result<String, String> {
    let sha = raw.trim();
    if !is_hex_sha(sha) {
        return Err(format!("invalid commit SHA `{sha}` resolved for `{rev}`"));
    }
    Ok(sha.to_owned())
}

fn peel_commit_sha_with(
    repo_root: &Path,
    oid: &str,
    git_program: &OsStr,
) -> Result<String, String> {
    let target = format!("{oid}^{{commit}}");
    let output = git_command(repo_root, git_program)
        .args(["rev-parse", "--verify", "--quiet", &target])
        .run_output(&format!("failed to run `git rev-parse --verify` for `{oid}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git rev-parse --verify` failed for `{oid}`: {}", stderr.trim()));
    }
    parse_resolved_commit_sha(&String::from_utf8_lossy(&output.stdout), oid)
}

fn resolve_candidate_range_with(
    repo_root: &Path,
    rev_range: &str,
    git_program: &OsStr,
) -> Result<ResolvedCandidateRange, String> {
    let output = git_command(repo_root, git_program)
        .args(["rev-parse", "--revs-only", rev_range, "--"])
        .run_output(&format!("failed to run `git rev-parse --revs-only` for `{rev_range}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`git rev-parse --revs-only` failed for `{rev_range}`: {}",
            stderr.trim()
        ));
    }
    let mut resolved =
        parse_resolved_rev_args(&String::from_utf8_lossy(&output.stdout), rev_range)?;
    if let Some(oid) = resolved.excluded_base {
        let peeled = peel_commit_sha_with(repo_root, &oid, git_program)?;
        resolved.excluded_base = Some(peeled);
    }
    Ok(resolved)
}

fn read_commit_timestamp_with(
    repo_root: &Path,
    sha: &str,
    git_program: &OsStr,
) -> Result<i64, String> {
    let output = git_command(repo_root, git_program)
        .args(["show", "-s", "--no-show-signature", "--encoding=UTF-8", "--format=%ct", sha, "--"])
        .run_output(&format!("failed to run `git show` for parent `{}`", short_commit_sha(sha)))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`git show` failed for parent `{}`: {}",
            short_commit_sha(sha),
            stderr.trim()
        ));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    parse_commit_timestamp(&raw, sha)
}

fn parse_non_merge_commits_stdout(
    raw_stdout: Vec<u8>,
    rev_range: &str,
) -> Result<Vec<(String, String)>, String> {
    let stdout = String::from_utf8(raw_stdout)
        .map_err(|err| format!("`git log` output for `{rev_range}` was not valid UTF-8: {err}"))?;

    let mut commits = Vec::new();
    for raw_record in stdout.split('\0') {
        if raw_record.is_empty() {
            continue;
        }
        let Some((sha, msg)) = raw_record.split_once('\x1f') else {
            return Err(format!("malformed `git log` record while reading `{rev_range}`"));
        };
        let sha_trimmed = sha.trim();
        if !is_hex_sha(sha_trimmed) {
            return Err(format!("malformed `git log` commit SHA while reading `{rev_range}`"));
        }
        commits.push((sha_trimmed.to_owned(), msg.to_owned()));
    }
    Ok(commits)
}

fn parse_candidate_commits_stdout(
    raw_stdout: Vec<u8>,
    rev_range: &str,
) -> Result<Vec<CommitRecord>, String> {
    let stdout = String::from_utf8(raw_stdout)
        .map_err(|err| format!("`git log` output for `{rev_range}` was not valid UTF-8: {err}"))?;

    let mut commits = Vec::new();
    for raw_record in stdout.split('\0') {
        if raw_record.is_empty() {
            continue;
        }
        let mut fields = raw_record.splitn(4, '\x1f');
        let sha = fields
            .next()
            .map(str::trim)
            .filter(|s| is_hex_sha(s))
            .ok_or_else(|| format!("malformed `git log` record while reading `{rev_range}`"))?;
        let parents_raw = fields
            .next()
            .ok_or_else(|| format!("malformed `git log` parents while reading `{rev_range}`"))?;
        let ct_raw = fields
            .next()
            .ok_or_else(|| format!("malformed `git log` timestamp while reading `{rev_range}`"))?;
        let message = fields
            .next()
            .ok_or_else(|| format!("malformed `git log` message while reading `{rev_range}`"))?;
        let committer_timestamp = parse_commit_timestamp(ct_raw, sha)?;
        let parents = parents_raw.split_ascii_whitespace().map(str::to_owned).collect();
        commits.push(CommitRecord {
            sha: sha.to_owned(),
            parents,
            committer_timestamp,
            message: message.to_owned(),
        });
    }
    Ok(commits)
}

fn read_non_merge_commits_with(
    repo_root: &Path,
    rev_range: &str,
    git_program: &OsStr,
) -> Result<Vec<(String, String)>, String> {
    let output = git_command(repo_root, git_program)
        .args([
            "log",
            "-z",
            "--no-show-signature",
            "--encoding=UTF-8",
            "--no-merges",
            "--format=%H%x1f%B",
            rev_range,
            "--",
        ])
        .run_output(&format!("failed to run `git log` for `{rev_range}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git log` failed for `{rev_range}`: {}", stderr.trim()));
    }
    parse_non_merge_commits_stdout(output.stdout, rev_range)
}

fn read_candidate_commits_with(
    repo_root: &Path,
    rev_args: &[String],
    rev_range: &str,
    git_program: &OsStr,
) -> Result<Vec<CommitRecord>, String> {
    let output = git_command(repo_root, git_program)
        .args([
            "log",
            "-z",
            "--no-show-signature",
            "--encoding=UTF-8",
            "--reverse",
            "--topo-order",
            "--format=%H%x1f%P%x1f%ct%x1f%B",
        ])
        .args(rev_args)
        .arg("--")
        .run_output(&format!("failed to run `git log` for `{rev_range}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git log` failed for `{rev_range}`: {}", stderr.trim()));
    }
    parse_candidate_commits_stdout(output.stdout, rev_range)
}

fn short_commit_sha(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

pub(crate) fn is_wip(subject: &str) -> bool {
    subject.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("[WIP]"))
}

pub(crate) fn autosquash_prefix(subject: &str) -> Option<&'static str> {
    for (wire, label) in [("fixup! ", "fixup!"), ("squash! ", "squash!"), ("amend! ", "amend!")] {
        if subject.starts_with(wire) {
            return Some(label);
        }
    }
    None
}

fn validate_non_merge_subject<'a>(
    short_sha: &str,
    subject_trimmed: &'a str,
) -> Result<&'a str, String> {
    if is_wip(subject_trimmed) {
        return Err(format!(
            "commit `{short_sha}` retains a `[WIP]` subject prefix (`{subject_trimmed}`); rewrite checkpoints into atomic commits before publishing"
        ));
    }
    if let Some(prefix) = autosquash_prefix(subject_trimmed) {
        return Err(format!(
            "commit `{short_sha}` retains an autosquash `{prefix}` subject prefix (`{subject_trimmed}`); squash into target commits before publishing"
        ));
    }
    let Some((verb, summary)) = subject_trimmed.split_once(' ') else {
        return Err(format!(
            "commit `{short_sha}` subject `{subject_trimmed}` must follow `<Verb> <summary>` using an `atomic-changes` verb"
        ));
    };
    if AtomicCommitVerb::parse(verb).is_err() {
        let valid_verbs: Vec<&str> =
            AtomicCommitVerb::members().iter().map(|v| v.as_str()).collect();
        return Err(format!(
            "commit `{short_sha}` subject `{subject_trimmed}` does not start with a valid `atomic-changes` verb ({})",
            valid_verbs.join(", "),
        ));
    }
    Ok(summary)
}

fn validate_trailer_block(
    short_sha: &str,
    subject_trimmed: &str,
    lines: &[&str],
    valid_task_ids: &BTreeSet<TaskId>,
) -> Result<usize, String> {
    let Some(last_blank_idx) = lines.iter().rposition(|line| line.trim_ascii().is_empty()) else {
        return Err(format!(
            "commit `{short_sha}` (`{subject_trimmed}`) is missing a required `Task: <ID>` trailer"
        ));
    };
    let trailer_lines = &lines[last_blank_idx + 1..];

    let mut parsed_trailers: Vec<(String, String)> = Vec::new();
    for &line in trailer_lines {
        if let Some(caps) = GIT_TRAILER_LINE_RE.captures(line) {
            parsed_trailers.push((caps[1].to_owned(), caps[2].trim_ascii().to_owned()));
            continue;
        }
        if (line.starts_with(' ') || line.starts_with('\t'))
            && let Some((_, prev_val)) = parsed_trailers.last_mut()
        {
            if !prev_val.is_empty() {
                prev_val.push(' ');
            }
            prev_val.push_str(line.trim_ascii());
            continue;
        }
        return Err(format!(
            "commit `{short_sha}` (`{subject_trimmed}`) final paragraph is not a valid git trailer block (offending line: `{line}`); place `Task: <ID>` in a trailing trailer paragraph"
        ));
    }

    let mut valid_task_count = 0usize;
    for (key, value) in &parsed_trailers {
        if key == "Task" {
            let task_id = TaskId::try_new(value.clone()).map_err(|err| {
                format!("commit `{short_sha}` has invalid `Task:` trailer value `{value}`: {err}")
            })?;
            if !valid_task_ids.contains(&task_id) {
                return Err(format!(
                    "commit `{short_sha}` references unknown `Task: {task_id}` not present in `plan.yaml` or `docs/plan-archive.yaml`"
                ));
            }
            valid_task_count += 1;
        } else if key.eq_ignore_ascii_case("task") {
            return Err(format!(
                "commit `{short_sha}` uses non-canonical `{key}:` trailer casing; use `Task: <ID>`"
            ));
        } else if key.eq_ignore_ascii_case("generated-by") && value.is_empty() {
            return Err(format!(
                "commit `{short_sha}` has an empty `{key}:` trailer value; provide a generator identifier or omit the trailer"
            ));
        }
    }

    if valid_task_count == 0 {
        return Err(format!(
            "commit `{short_sha}` (`{subject_trimmed}`) is missing a required `Task: <ID>` trailer"
        ));
    }

    Ok(last_blank_idx + 1)
}

fn validate_commit_message(
    sha: &str,
    raw_message: &str,
    valid_task_ids: &BTreeSet<TaskId>,
) -> Result<(), String> {
    let short_sha = short_commit_sha(sha);
    let mut lines: Vec<&str> = raw_message.lines().collect();
    while lines.last().is_some_and(|line| line.trim_ascii().is_empty()) {
        lines.pop();
    }

    let Some(&subject) = lines.first() else {
        return Err(format!("commit `{short_sha}` has an empty commit message"));
    };
    let subject_trimmed = subject.trim_ascii();
    if subject_trimmed.is_empty() {
        return Err(format!("commit `{short_sha}` has an empty subject line"));
    }

    let _summary = validate_non_merge_subject(short_sha, subject_trimmed)?;
    let _trailer_start =
        validate_trailer_block(short_sha, subject_trimmed, &lines, valid_task_ids)?;
    Ok(())
}

/// Check whether `subject` follows the canonical merge-commit subject form:
/// `Merge <source> onto <target>` or `Merge <source> into <target>`.
fn is_canonical_merge_subject(subject: &str) -> bool {
    let mut parts = subject.split(' ');
    let Some("Merge") = parts.next() else {
        return false;
    };
    let (Some(source), Some(prep), Some(target), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let valid_prep = prep == "onto" || prep == "into";
    let valid_source = !source.is_empty() && !source.chars().any(char::is_whitespace);
    let valid_target =
        !target.is_empty() && !target.ends_with('.') && !target.chars().any(char::is_whitespace);
    valid_prep && valid_source && valid_target
}

fn contains_compound_conjunction(summary: &str) -> bool {
    summary.split(|ch: char| ch.is_whitespace() || matches!(ch, '/' | '\u{2013}' | '\u{2014}')).any(
        |word| {
            let bare = word.trim_matches(|ch: char| !ch.is_alphanumeric());
            bare.eq_ignore_ascii_case("and") || bare.eq_ignore_ascii_case("or")
        },
    )
}

fn validate_candidate_body_and_widths(
    short_sha: &str,
    lines: &[&str],
    trailer_start: usize,
) -> Result<(), String> {
    for (idx, &line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        if idx < trailer_start && line.len() > MAX_LINE_BYTES {
            return Err(format!(
                "commit `{short_sha}` line {line_no} exceeds {MAX_LINE_BYTES} bytes ({} bytes)",
                line.len()
            ));
        }
    }

    for (idx, &line) in lines.iter().enumerate().skip(2) {
        let line_no = idx + 1;
        let trimmed = line.trim_start();
        if ["What:", "Why:", "How:"].iter().any(|label| trimmed.starts_with(label)) {
            return Err(format!(
                "commit `{short_sha}` line {line_no} uses forbidden `What:`/`Why:`/`How:` label"
            ));
        }
        if idx < trailer_start
            && let Some(rest) = trimmed.strip_prefix(['-', '*'])
        {
            let valid_bullet = rest.chars().next().is_some_and(char::is_whitespace) && {
                let action = rest.trim_start();
                action.split_once(' ').is_some_and(|(verb, reason)| {
                    AtomicCommitVerb::parse(verb).is_ok()
                        && reason.strip_suffix('.').is_some_and(|body| !body.trim().is_empty())
                })
            };
            if !valid_bullet {
                return Err(format!(
                    "commit `{short_sha}` line {line_no} bullet must follow `- <Verb> <reason>.`"
                ));
            }
        }
    }
    Ok(())
}

/// Validate a single commit message in candidate-range admission mode.
pub(crate) fn validate_candidate_commit_message(
    sha: &str,
    is_merge: bool,
    raw_message: &str,
    valid_task_ids: &BTreeSet<TaskId>,
) -> Result<(), String> {
    let short_sha = short_commit_sha(sha);
    let mut lines: Vec<&str> = raw_message.lines().collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    let Some(&subject) = lines.first() else {
        return Err(format!("commit `{short_sha}` has an empty commit message"));
    };
    for (idx, &line) in lines.iter().enumerate() {
        if line.ends_with(char::is_whitespace) {
            return Err(format!(
                "commit `{short_sha}` line {} contains trailing whitespace",
                idx + 1
            ));
        }
    }
    if subject.is_empty() || subject.starts_with(char::is_whitespace) {
        return Err(format!("commit `{short_sha}` has an empty or indented subject line"));
    }

    if is_merge {
        if !is_canonical_merge_subject(subject) {
            return Err(format!(
                "merge commit `{short_sha}` subject `{subject}` must follow `Merge <source> onto|into <target>` without a trailing period"
            ));
        }
    } else {
        let summary = validate_non_merge_subject(short_sha, subject)?;
        if subject.ends_with('.') {
            return Err(format!(
                "commit `{short_sha}` subject `{subject}` must not end with a trailing period"
            ));
        }
        if contains_compound_conjunction(summary) {
            return Err(format!(
                "commit `{short_sha}` subject `{subject}` contains compound `and`/`or`; split into separate atomic commits"
            ));
        }
    }

    if let Some(&second) = lines.get(1)
        && !second.is_empty()
    {
        return Err(format!(
            "commit `{short_sha}` must separate subject and body with a blank line"
        ));
    }

    let trailer_start = validate_trailer_block(short_sha, subject, &lines, valid_task_ids)?;
    validate_candidate_body_and_widths(short_sha, &lines, trailer_start)
}

/// Validate every commit in a candidate range for message syntax, merge-commit
/// form, and strictly monotonic committer timestamps across all non-base parents.
fn validate_candidate_commits_with(
    commits: &[CommitRecord],
    excluded_base: Option<&str>,
    valid_task_ids: &BTreeSet<TaskId>,
    lookup_parent_ct: &mut dyn FnMut(&str) -> Result<i64, String>,
) -> Result<(), String> {
    let mut seen_timestamps: BTreeMap<String, i64> = BTreeMap::new();
    for commit in commits {
        for parent in &commit.parents {
            if excluded_base == Some(parent.as_str()) {
                continue;
            }
            let parent_ct = if let Some(&ct) = seen_timestamps.get(parent) {
                ct
            } else {
                let ct = lookup_parent_ct(parent)?;
                seen_timestamps.insert(parent.clone(), ct);
                ct
            };
            if commit.committer_timestamp <= parent_ct {
                return Err(format!(
                    "commit `{}` committer timestamp ({}) is not strictly greater than parent `{}` ({parent_ct})",
                    short_commit_sha(&commit.sha),
                    commit.committer_timestamp,
                    short_commit_sha(parent),
                ));
            }
        }
        validate_candidate_commit_message(
            &commit.sha,
            commit.parents.len() >= 2,
            &commit.message,
            valid_task_ids,
        )?;
        seen_timestamps.insert(commit.sha.clone(), commit.committer_timestamp);
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests initialize disposable local git repositories"
)]
#[path = "../tests/unit/commit_msg.rs"]
mod tests;

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "property tests initialize disposable local git repositories"
)]
#[path = "../tests/property/commit_msg.rs"]
mod proptests;
