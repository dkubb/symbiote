//! `plan.yaml` and optional `docs/plan-archive.yaml` completed-task provenance
//! ratchet (`HEAD` branch-ancestry OID verification, non-empty string evidence
//! enforcement, cross-file uniqueness, and active-dependent archival guards).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use yaml_rust2::{Yaml, YamlLoader};

use crate::domain::{GateKind, GitOid, TaskId};
use crate::runner::NullStdinCommand;

/// Repository-relative path to the optional archived completed-task manifest.
pub(crate) const PLAN_ARCHIVE_REL_PATH: &str = "docs/plan-archive.yaml";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ManifestKind {
    ActivePlan,
    Archive,
}

enum ParsedPlanOid {
    Valid(GitOid),
    InvalidSyntax(String),
}

struct CompletedPlanTask {
    id: TaskId,
    source: String,
    git_head_revision: Option<ParsedPlanOid>,
    has_evidence_or_waiver: bool,
    is_decision_record: bool,
}

struct ActivePlanDependent {
    id: TaskId,
    status: String,
    depends_on: Vec<TaskId>,
}

/// Enforce that every `completed` task in `plan.yaml` and optional
/// `docs/plan-archive.yaml` has a `git_head_revision` commit OID that is an
/// ancestor of `HEAD` and a non-empty YAML string `evidence:` or
/// `evidence_waived:` field (or complete `decision:` record), that task IDs are
/// globally unique across both files, and that archived tasks are `completed`
/// with no non-completed dependents remaining in `plan.yaml`.
pub(crate) fn check_plan_yaml_provenance(repo_root: &Path) -> Result<(), String> {
    check_plan_yaml_provenance_with_git(repo_root, "git")
}

pub(super) fn check_plan_yaml_provenance_with_git(
    repo_root: &Path,
    git_bin: &str,
) -> Result<(), String> {
    let plan_path = repo_root.join("plan.yaml");
    if !plan_path.is_file() {
        return Err(format!("missing plan manifest `{}`", plan_path.display()));
    }
    let content = fs::read_to_string(&plan_path)
        .map_err(|err| format!("failed to read `{}`: {err}", plan_path.display()))?;

    let mut seen_ids = BTreeSet::new();
    let mut completed = Vec::new();
    let mut active_dependents = Vec::new();
    let mut archived_ids = BTreeSet::new();

    parse_manifest_tasks(
        &plan_path,
        &content,
        ManifestKind::ActivePlan,
        &mut seen_ids,
        &mut completed,
        &mut active_dependents,
        &mut archived_ids,
    )?;

    let archive_path = repo_root.join(PLAN_ARCHIVE_REL_PATH);
    if archive_path.is_file() {
        let archive_content = fs::read_to_string(&archive_path)
            .map_err(|err| format!("failed to read `{}`: {err}", archive_path.display()))?;
        parse_manifest_tasks(
            &archive_path,
            &archive_content,
            ManifestKind::Archive,
            &mut seen_ids,
            &mut completed,
            &mut active_dependents,
            &mut archived_ids,
        )?;
    }

    for dependent in &active_dependents {
        for dep_id in &dependent.depends_on {
            if archived_ids.contains(dep_id) {
                return Err(format!(
                    "archived task `{dep_id}` in `{}` is still referenced by active dependent `{}` (status `{}`) in `{}`",
                    archive_path.display(),
                    dependent.id,
                    dependent.status,
                    plan_path.display(),
                ));
            }
        }
    }

    for task in &completed {
        if !task.has_evidence_or_waiver {
            return Err(format!(
                "completed task `{}` in `{}` lacks non-empty string `evidence:` or `evidence_waived:`",
                task.id, task.source,
            ));
        }
    }

    let syntax_valid_oids: Vec<&GitOid> = completed
        .iter()
        .filter_map(|task| match task.git_head_revision.as_ref() {
            Some(ParsedPlanOid::Valid(oid)) => Some(oid),
            _ => None,
        })
        .collect();
    let is_shallow = is_git_shallow_repository(git_bin, repo_root)?;
    let ancestor_commits: BTreeSet<GitOid> = if is_shallow {
        BTreeSet::new()
    } else {
        resolve_head_ancestor_oids_batch(git_bin, repo_root, &syntax_valid_oids)?
    };

    for task in &completed {
        let oid_problem = match task.git_head_revision.as_ref() {
            None if task.is_decision_record => None,
            None => Some("missing `git_head_revision`".to_owned()),
            Some(ParsedPlanOid::InvalidSyntax(rev)) => Some(format!("invalid OID syntax `{rev}`")),
            Some(ParsedPlanOid::Valid(oid)) if is_shallow => oid
                .is_zero_padded_placeholder()
                .then(|| format!("zero-padded placeholder OID `{oid}`")),
            Some(ParsedPlanOid::Valid(oid)) => (!ancestor_commits.contains(oid))
                .then(|| format!("commit OID `{oid}` is not an ancestor of `HEAD`")),
        };
        if let Some(reason) = oid_problem {
            return Err(format!(
                "completed task `{}` in `{}` has invalid `git_head_revision`: {reason}",
                task.id, task.source,
            ));
        }
    }

    Ok(())
}

fn yaml_value_is_non_empty_string(val: &Yaml) -> bool {
    matches!(val, Yaml::String(s) if !s.trim().is_empty())
}

fn parse_manifest_tasks(
    manifest_path: &Path,
    content: &str,
    kind: ManifestKind,
    seen_ids: &mut BTreeSet<TaskId>,
    completed: &mut Vec<CompletedPlanTask>,
    active_dependents: &mut Vec<ActivePlanDependent>,
    archived_ids: &mut BTreeSet<TaskId>,
) -> Result<(), String> {
    let docs = YamlLoader::load_from_str(content)
        .map_err(|err| format!("failed to parse YAML in `{}`: {err}", manifest_path.display()))?;
    let Some(root) = docs.first().and_then(Yaml::as_hash) else {
        return Err(format!("expected top-level YAML mapping in `{}`", manifest_path.display()));
    };
    let tasks_key = Yaml::String("tasks".to_owned());
    let Some(tasks) = root.get(&tasks_key).and_then(Yaml::as_vec) else {
        return Err(format!("missing `tasks:` sequence in `{}`", manifest_path.display()));
    };

    let id_key = Yaml::String("id".to_owned());
    let status_key = Yaml::String("status".to_owned());
    let depends_on_key = Yaml::String("depends_on".to_owned());
    let rev_key = Yaml::String("git_head_revision".to_owned());
    let ev_key = Yaml::String("evidence".to_owned());
    let waived_key = Yaml::String("evidence_waived".to_owned());
    let decision_key = Yaml::String("decision".to_owned());
    let answer_key = Yaml::String("answer".to_owned());
    let decision_maker_key = Yaml::String("decision_maker".to_owned());
    let source = manifest_path.display().to_string();

    for (idx, item) in tasks.iter().enumerate() {
        let Some(map) = item.as_hash() else {
            return Err(format!("task entry #{idx} in `{source}` is not a YAML mapping"));
        };
        let Some(raw_id) = map.get(&id_key).and_then(Yaml::as_str) else {
            return Err(format!("task entry #{idx} in `{source}` is missing string `id`"));
        };
        let id = TaskId::try_new(raw_id.to_owned()).map_err(|err| {
            format!("task entry #{idx} in `{source}` has invalid or empty `id` `{raw_id}`: {err}")
        })?;
        if !seen_ids.insert(id.clone()) {
            return Err(format!("duplicate task `id` `{id}` in `{source}`"));
        }
        let status = map.get(&status_key).and_then(Yaml::as_str).map_or("", str::trim);
        if status != "completed" {
            if kind == ManifestKind::Archive {
                return Err(format!(
                    "archived task `{id}` in `{source}` has non-completed status `{status}`; only `completed` tasks may be archived"
                ));
            }
            let depends_on = map
                .get(&depends_on_key)
                .and_then(Yaml::as_vec)
                .into_iter()
                .flatten()
                .filter_map(|dep| dep.as_str().and_then(|raw| TaskId::try_new(raw.to_owned()).ok()))
                .collect();
            active_dependents.push(ActivePlanDependent {
                id,
                status: status.to_owned(),
                depends_on,
            });
            continue;
        }
        if kind == ManifestKind::Archive {
            archived_ids.insert(id.clone());
        }
        let git_head_revision =
            map.get(&rev_key).and_then(Yaml::as_str).map(str::trim).filter(|s| !s.is_empty()).map(
                |raw| match GitOid::try_new(raw.to_owned()) {
                    Ok(oid) => ParsedPlanOid::Valid(oid),
                    Err(_) => ParsedPlanOid::InvalidSyntax(raw.to_owned()),
                },
            );
        let has_evidence = map.get(&ev_key).is_some_and(yaml_value_is_non_empty_string);
        let has_waiver = map.get(&waived_key).is_some_and(yaml_value_is_non_empty_string);
        let is_decision_record = map.get(&decision_key).and_then(Yaml::as_hash).is_some_and(|d| {
            d.get(&answer_key).is_some_and(yaml_value_is_non_empty_string)
                && d.get(&decision_maker_key).is_some_and(yaml_value_is_non_empty_string)
                && d.get(&ev_key).is_some_and(yaml_value_is_non_empty_string)
        });
        completed.push(CompletedPlanTask {
            id,
            source: source.clone(),
            git_head_revision,
            has_evidence_or_waiver: has_evidence || has_waiver || is_decision_record,
            is_decision_record,
        });
    }

    Ok(())
}

fn run_git_output(
    git_bin: &str,
    repo_root: &Path,
    args: &[&str],
    label: &str,
) -> Result<std::process::Output, String> {
    NullStdinCommand::new(git_bin, GateKind::LocalHelper)
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .run_output(&format!("failed to run `{label}`"))
}

fn is_git_shallow_repository(git_bin: &str, repo_root: &Path) -> Result<bool, String> {
    let output = run_git_output(
        git_bin,
        repo_root,
        &["rev-parse", "--is-shallow-repository"],
        "git rev-parse --is-shallow-repository",
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`git rev-parse --is-shallow-repository` failed in `{}`: {}",
            repo_root.display(),
            stderr.trim(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "true")
}

fn is_commit_ancestor_of_head(
    git_bin: &str,
    repo_root: &Path,
    oid: &GitOid,
) -> Result<bool, String> {
    run_git_output(
        git_bin,
        repo_root,
        &["merge-base", "--is-ancestor", oid.as_str(), "HEAD"],
        "git merge-base --is-ancestor",
    )
    .map(|output| output.status.success())
}

pub(super) fn resolve_head_ancestor_oids_batch(
    git_bin: &str,
    repo_root: &Path,
    oids: &[&GitOid],
) -> Result<BTreeSet<GitOid>, String> {
    let mut unique: Vec<&GitOid> = Vec::new();
    let mut seen: BTreeSet<&GitOid> = BTreeSet::new();
    for &oid in oids {
        if seen.insert(oid) {
            unique.push(oid);
        }
    }
    if unique.is_empty() {
        return Ok(BTreeSet::new());
    }

    let output = run_git_output(git_bin, repo_root, &["rev-list", "HEAD"], "git rev-list HEAD")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git rev-list HEAD` failed: {}", stderr.trim()));
    }
    let head_ancestors: BTreeSet<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_ascii_lowercase())
        .filter(|line| !line.is_empty())
        .collect();

    let mut resolved = BTreeSet::new();
    for &oid in &unique {
        let is_ancestor = if oid.as_str().len() == 40 {
            head_ancestors.contains(&oid.as_str().to_ascii_lowercase())
        } else {
            is_commit_ancestor_of_head(git_bin, repo_root, oid)?
        };
        if is_ancestor {
            resolved.insert(oid.clone());
        }
    }
    Ok(resolved)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "property tests initialize disposable local git repositories"
)]
#[path = "../../tests/property/verify_checks/plan_provenance.rs"]
mod proptests;
