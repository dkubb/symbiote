//! `plan.yaml` completed-task provenance ratchet (git OID reachability and
//! non-empty evidence enforcement).

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use yaml_rust2::{Yaml, YamlLoader};

use crate::domain::{GitOid, TaskId};

/// Shrinking allow-list of completed `plan.yaml` tasks with pre-existing
/// zero-padded unresolvable `git_head_revision` OIDs (emptied once all broken
/// OIDs were repaired).
///
/// Origin task: `T-VERIFY-GATE-AND-DOC-HONESTY`.
/// Revisit when: keep permanently empty; any non-empty entry would re-admit
/// unresolvable `git_head_revision` debt.
const PLAN_BROKEN_OID_ALLOWLIST: &[&str] = &[];

/// Shrinking allow-list of pre-v3 completed `plan.yaml` tasks that predate the
/// `evidence:` / `evidence_waived:` requirement (emptied once all 69 historical
/// tasks received explicit waiver records under
/// `T-AUDIT-COMPLETED-PLAN-CLAUSE-PARITY`).
///
/// Origin task: `T-VERIFY-GATE-AND-DOC-HONESTY`.
/// Revisit when: keep permanently empty; no completed task may omit evidence.
const PLAN_MISSING_EVIDENCE_ALLOWLIST: &[&str] = &[];

enum ParsedPlanOid {
    Valid(GitOid),
    InvalidSyntax(String),
}

struct CompletedPlanTask {
    id: TaskId,
    git_head_revision: Option<ParsedPlanOid>,
    has_evidence_or_waiver: bool,
    is_decision_record: bool,
}

/// Enforce that every `completed` task in `plan.yaml` has a resolvable
/// `git_head_revision` commit OID and a non-empty `evidence:` or
/// `evidence_waived:` field, governed by shrinking allow-lists for pre-v3 debt.
pub(crate) fn check_plan_yaml_provenance(repo_root: &Path) -> Result<(), String> {
    check_plan_yaml_provenance_with(
        repo_root,
        PLAN_BROKEN_OID_ALLOWLIST,
        PLAN_MISSING_EVIDENCE_ALLOWLIST,
    )
}

pub(super) fn check_plan_yaml_provenance_with(
    repo_root: &Path,
    broken_oid_allowlist: &[&str],
    missing_evidence_allowlist: &[&str],
) -> Result<(), String> {
    let plan_path = repo_root.join("plan.yaml");
    if !plan_path.is_file() {
        return Err(format!("missing plan manifest `{}`", plan_path.display()));
    }
    let content = fs::read_to_string(&plan_path)
        .map_err(|err| format!("failed to read `{}`: {err}", plan_path.display()))?;
    let completed = parse_completed_plan_tasks(&plan_path, &content)?;

    let missing_ev_allowed: BTreeSet<TaskId> = missing_evidence_allowlist
        .iter()
        .map(|raw| {
            TaskId::try_new((*raw).to_owned()).map_err(|err| {
                format!("invalid PLAN_MISSING_EVIDENCE_ALLOWLIST entry `{raw}`: {err}")
            })
        })
        .collect::<Result<_, _>>()?;
    let mut observed_missing_ev = BTreeSet::new();
    for task in &completed {
        if !task.has_evidence_or_waiver {
            if missing_ev_allowed.contains(&task.id) {
                observed_missing_ev.insert(task.id.clone());
            } else {
                return Err(format!(
                    "completed task `{}` in `{}` lacks non-empty `evidence:` or `evidence_waived:`",
                    task.id,
                    plan_path.display(),
                ));
            }
        }
    }
    for allowed in &missing_ev_allowed {
        if !observed_missing_ev.contains(allowed) {
            return Err(format!(
                "stale PLAN_MISSING_EVIDENCE_ALLOWLIST entry `{allowed}`: remove it from `xtask/src/verify_checks/plan_provenance.rs` to tighten the ratchet"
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
    let is_shallow = is_git_shallow_repository(repo_root)?;
    let resolved_commits: BTreeSet<GitOid> = if is_shallow {
        BTreeSet::new()
    } else {
        resolve_git_commit_oids_batch(repo_root, &syntax_valid_oids)?
    };

    let broken_oid_allowed: BTreeSet<TaskId> = broken_oid_allowlist
        .iter()
        .map(|raw| {
            TaskId::try_new((*raw).to_owned())
                .map_err(|err| format!("invalid PLAN_BROKEN_OID_ALLOWLIST entry `{raw}`: {err}"))
        })
        .collect::<Result<_, _>>()?;
    let mut observed_broken_oids = BTreeSet::new();
    for task in &completed {
        let oid_problem = match task.git_head_revision.as_ref() {
            None if task.is_decision_record => None,
            None => Some("missing `git_head_revision`".to_owned()),
            Some(ParsedPlanOid::InvalidSyntax(rev)) => Some(format!("invalid OID syntax `{rev}`")),
            Some(ParsedPlanOid::Valid(oid)) if is_shallow => oid
                .is_zero_padded_placeholder()
                .then(|| format!("zero-padded placeholder OID `{oid}`")),
            Some(ParsedPlanOid::Valid(oid)) => (!resolved_commits.contains(oid))
                .then(|| format!("unresolvable commit OID `{oid}`")),
        };
        if let Some(reason) = oid_problem {
            if broken_oid_allowed.contains(&task.id) {
                observed_broken_oids.insert(task.id.clone());
            } else {
                return Err(format!(
                    "completed task `{}` in `{}` has invalid `git_head_revision`: {reason}",
                    task.id,
                    plan_path.display(),
                ));
            }
        }
    }
    for allowed in &broken_oid_allowed {
        if !observed_broken_oids.contains(allowed) {
            return Err(format!(
                "stale PLAN_BROKEN_OID_ALLOWLIST entry `{allowed}`: remove it from `xtask/src/verify_checks/plan_provenance.rs` to tighten the ratchet"
            ));
        }
    }

    Ok(())
}

fn yaml_value_is_non_empty(val: &Yaml) -> bool {
    match val {
        Yaml::String(s) => !s.trim().is_empty(),
        Yaml::Array(arr) => !arr.is_empty(),
        Yaml::Hash(map) => !map.is_empty(),
        Yaml::Integer(_) | Yaml::Real(_) | Yaml::Boolean(_) => true,
        Yaml::Null | Yaml::Alias(_) | Yaml::BadValue => false,
    }
}

fn parse_completed_plan_tasks(
    plan_path: &Path,
    content: &str,
) -> Result<Vec<CompletedPlanTask>, String> {
    let docs = YamlLoader::load_from_str(content)
        .map_err(|err| format!("failed to parse YAML in `{}`: {err}", plan_path.display()))?;
    let Some(root) = docs.first().and_then(Yaml::as_hash) else {
        return Err(format!("expected top-level YAML mapping in `{}`", plan_path.display()));
    };
    let tasks_key = Yaml::String("tasks".to_owned());
    let Some(tasks) = root.get(&tasks_key).and_then(Yaml::as_vec) else {
        return Err(format!("missing `tasks:` sequence in `{}`", plan_path.display()));
    };

    let id_key = Yaml::String("id".to_owned());
    let status_key = Yaml::String("status".to_owned());
    let rev_key = Yaml::String("git_head_revision".to_owned());
    let ev_key = Yaml::String("evidence".to_owned());
    let waived_key = Yaml::String("evidence_waived".to_owned());
    let decision_key = Yaml::String("decision".to_owned());
    let answer_key = Yaml::String("answer".to_owned());
    let decision_maker_key = Yaml::String("decision_maker".to_owned());

    let mut seen_ids = BTreeSet::new();
    let mut completed = Vec::new();
    for (idx, item) in tasks.iter().enumerate() {
        let Some(map) = item.as_hash() else {
            return Err(format!(
                "task entry #{idx} in `{}` is not a YAML mapping",
                plan_path.display(),
            ));
        };
        let Some(raw_id) = map.get(&id_key).and_then(Yaml::as_str) else {
            return Err(format!(
                "task entry #{idx} in `{}` is missing string `id`",
                plan_path.display(),
            ));
        };
        let id = TaskId::try_new(raw_id.to_owned()).map_err(|err| {
            format!(
                "task entry #{idx} in `{}` has invalid or empty `id` `{raw_id}`: {err}",
                plan_path.display()
            )
        })?;
        if !seen_ids.insert(id.clone()) {
            return Err(format!("duplicate task `id` `{id}` in `{}`", plan_path.display()));
        }
        let status = map.get(&status_key).and_then(Yaml::as_str).map_or("", str::trim);
        if status != "completed" {
            continue;
        }
        let git_head_revision =
            map.get(&rev_key).and_then(Yaml::as_str).map(str::trim).filter(|s| !s.is_empty()).map(
                |raw| match GitOid::try_new(raw.to_owned()) {
                    Ok(oid) => ParsedPlanOid::Valid(oid),
                    Err(_) => ParsedPlanOid::InvalidSyntax(raw.to_owned()),
                },
            );
        let has_evidence = map.get(&ev_key).is_some_and(yaml_value_is_non_empty);
        let has_waiver = map.get(&waived_key).is_some_and(yaml_value_is_non_empty);
        let is_decision_record = map.get(&decision_key).and_then(Yaml::as_hash).is_some_and(|d| {
            d.get(&answer_key).is_some_and(yaml_value_is_non_empty)
                && d.get(&decision_maker_key).is_some_and(yaml_value_is_non_empty)
                && d.get(&ev_key).is_some_and(yaml_value_is_non_empty)
        });
        completed.push(CompletedPlanTask {
            id,
            git_head_revision,
            has_evidence_or_waiver: has_evidence || has_waiver || is_decision_record,
            is_decision_record,
        });
    }

    Ok(completed)
}

fn is_git_shallow_repository(repo_root: &Path) -> Result<bool, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--is-shallow-repository"])
        .output()
        .map_err(|err| format!("failed to run `git rev-parse --is-shallow-repository`: {err}"))?;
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

fn resolve_git_commit_oids_batch(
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

    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--batch-check=%(objecttype)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn `git cat-file --batch-check`: {err}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        for oid in &unique {
            writeln!(stdin, "{oid}")
                .map_err(|err| format!("failed to write OID to `git cat-file`: {err}"))?;
        }
    }

    let output =
        child.wait_with_output().map_err(|err| format!("failed to await `git cat-file`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git cat-file --batch-check` failed: {}", stderr.trim()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() != unique.len() {
        return Err(format!(
            "`git cat-file --batch-check` returned {} lines for {} OIDs",
            lines.len(),
            unique.len(),
        ));
    }

    let mut resolved = BTreeSet::new();
    for (&oid, line) in unique.iter().zip(lines.iter()) {
        if line.trim() == "commit" {
            resolved.insert(oid.clone());
        }
    }
    Ok(resolved)
}
