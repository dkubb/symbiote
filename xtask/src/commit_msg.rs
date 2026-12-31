//! Commit-message subject and `Task:` trailer verification gate for
//! `cargo xtask commit-msg [RANGE]`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;
use yaml_rust2::{Yaml, YamlLoader};

use crate::domain::{AtomicCommitVerb, GateKind, TaskId};
use crate::runner::NullStdinCommand;

/// Pinned baseline commit SHA (`d766ad76`) after which every non-merge commit
/// on `HEAD` must carry a valid `Task: <ID>` trailer resolving to `plan.yaml`.
pub const DEFAULT_COMMIT_MSG_BASELINE: &str = "d766ad768055880047df9c80ed3cad02e8e84beb";

// Anchored RFC822-style git trailer matcher (`Key: value` with bounded key length).
static GIT_TRAILER_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^([A-Za-z][A-Za-z0-9-]{0,63}):[ \t]*(.*)$")
        .expect("GIT_TRAILER_LINE_RE must compile")
});

#[derive(Debug, Clone, PartialEq, Eq)]
enum CommitRangeSpec {
    DefaultSinceBaseline,
    Explicit(String),
}

fn parse_commit_range(extra_args: &[String]) -> Result<CommitRangeSpec, String> {
    match extra_args {
        [] => Ok(CommitRangeSpec::DefaultSinceBaseline),
        [raw] if !raw.trim().is_empty() && !raw.starts_with('-') => {
            Ok(CommitRangeSpec::Explicit(raw.trim().to_owned()))
        }
        _ => Err(format!(
            "unsupported commit-msg arguments: `{}`; expected optional `<RANGE>` (defaults to `{}..HEAD`)",
            extra_args.join(" "),
            &DEFAULT_COMMIT_MSG_BASELINE[..8],
        )),
    }
}

/// Run `cargo xtask commit-msg [RANGE]` against `repo_root`, validating that
/// every non-merge commit in `[RANGE]` (defaulting to
/// `DEFAULT_COMMIT_MSG_BASELINE..HEAD`) follows `atomic-changes` verb syntax,
/// has no `[WIP]` subject prefix, carries a valid `Task: <ID>` trailer whose
/// ID exists in `plan.yaml`, and cleanly accepts optional `Generated-by:`
/// trailers.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    run_and_print_with(repo_root, extra_args, DEFAULT_COMMIT_MSG_BASELINE, OsStr::new("git"))
}

pub(crate) fn run_and_print_with(
    repo_root: &Path,
    extra_args: &[String],
    baseline_sha: &str,
    git_program: &OsStr,
) -> Result<(), String> {
    let range_spec = parse_commit_range(extra_args)?;
    let count = run_with_baseline_and_git(repo_root, extra_args, baseline_sha, git_program)?;
    let range_label = match range_spec {
        CommitRangeSpec::DefaultSinceBaseline => {
            format!("{}..HEAD", short_commit_sha(baseline_sha))
        }
        CommitRangeSpec::Explicit(range) => range,
    };
    println!("commit-msg: verified {count} commit(s) in `{range_label}` against `plan.yaml`");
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

pub(crate) fn run_with_baseline_and_git(
    repo_root: &Path,
    extra_args: &[String],
    baseline_sha: &str,
    git_program: &OsStr,
) -> Result<usize, String> {
    let range_spec = parse_commit_range(extra_args)?;
    let valid_task_ids = load_plan_task_ids(repo_root)?;
    let rev_range = match range_spec {
        CommitRangeSpec::DefaultSinceBaseline => {
            ensure_baseline_is_ancestor_with(repo_root, baseline_sha, git_program)?;
            format!("{baseline_sha}..HEAD")
        }
        CommitRangeSpec::Explicit(range) => range,
    };

    let commits = read_non_merge_commits_with(repo_root, &rev_range, git_program)?;
    for (sha, raw_message) in &commits {
        validate_commit_message(sha, raw_message, &valid_task_ids)?;
    }
    Ok(commits.len())
}

/// Repository-relative path to the optional archived completed-task manifest.
const PLAN_ARCHIVE_REL_PATH: &str = "docs/plan-archive.yaml";

fn load_task_ids_from_manifest(path: &Path, ids: &mut BTreeSet<TaskId>) -> Result<(), String> {
    let content = fs::read_to_string(path)
        .map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
    let docs = YamlLoader::load_from_str(&content)
        .map_err(|err| format!("failed to parse YAML in `{}`: {err}", path.display()))?;
    let Some(root) = docs.first().and_then(Yaml::as_hash) else {
        return Err(format!("expected top-level YAML mapping in `{}`", path.display()));
    };
    let tasks_key = Yaml::String("tasks".to_owned());
    let Some(tasks) = root.get(&tasks_key).and_then(Yaml::as_vec) else {
        return Err(format!("missing `tasks:` sequence in `{}`", path.display()));
    };

    let id_key = Yaml::String("id".to_owned());
    for (idx, item) in tasks.iter().enumerate() {
        let Some(map) = item.as_hash() else {
            return Err(format!("task entry #{idx} in `{}` is not a YAML mapping", path.display()));
        };
        let Some(raw_id) = map.get(&id_key).and_then(Yaml::as_str) else {
            return Err(format!(
                "task entry #{idx} in `{}` is missing string `id`",
                path.display()
            ));
        };
        let id = TaskId::try_new(raw_id.to_owned()).map_err(|err| {
            format!(
                "task entry #{idx} in `{}` has invalid or empty `id` `{raw_id}`: {err}",
                path.display()
            )
        })?;
        ids.insert(id);
    }
    Ok(())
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

fn ensure_baseline_is_ancestor_with(
    repo_root: &Path,
    baseline_sha: &str,
    git_program: &OsStr,
) -> Result<(), String> {
    let status = NullStdinCommand::new(git_program, GateKind::LocalHelper)
        .arg("-C")
        .arg(repo_root)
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

fn parse_non_merge_commits_stdout(
    raw_stdout: Vec<u8>,
    rev_range: &str,
) -> Result<Vec<(String, String)>, String> {
    let stdout = String::from_utf8(raw_stdout)
        .map_err(|err| format!("`git log` output for `{rev_range}` was not valid UTF-8: {err}"))?;

    let mut commits = Vec::new();
    for raw_record in stdout.split('\x1e') {
        let trimmed = raw_record.trim_start_matches(['\n', '\r']);
        if trimmed.is_empty() {
            continue;
        }
        let Some((sha, msg)) = trimmed.split_once('\x1f') else {
            return Err(format!("malformed `git log` record while reading `{rev_range}`"));
        };
        commits.push((sha.trim().to_owned(), msg.to_owned()));
    }
    Ok(commits)
}

fn read_non_merge_commits_with(
    repo_root: &Path,
    rev_range: &str,
    git_program: &OsStr,
) -> Result<Vec<(String, String)>, String> {
    let output = NullStdinCommand::new(git_program, GateKind::LocalHelper)
        .arg("-C")
        .arg(repo_root)
        .args(["log", "--no-merges", "--format=%H%x1f%B%x1e", rev_range])
        .run_output(&format!("failed to run `git log` for `{rev_range}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git log` failed for `{rev_range}`: {}", stderr.trim()));
    }
    parse_non_merge_commits_stdout(output.stdout, rev_range)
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

fn validate_commit_message(
    sha: &str,
    raw_message: &str,
    valid_task_ids: &BTreeSet<TaskId>,
) -> Result<(), String> {
    let short_sha = short_commit_sha(sha);
    let normalized = raw_message.replace("\r\n", "\n");
    let mut lines: Vec<&str> = normalized.lines().collect();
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

    let Some((verb, _summary)) = subject_trimmed.split_once(' ') else {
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
