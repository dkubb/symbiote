//! `plan.yaml` root (`PlanFork`) and leaf (`PlanJoin`) port-budget ratchet.
//!
//! Warns at the 48-task soft threshold and fails closed above the 64-port
//! `symbiote-petri` ceiling (`MAX_OUTPUT_PLACES` / `MAX_INPUT_PORTS`).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use yaml_rust2::{Yaml, YamlLoader};

use crate::domain::TaskId;

/// Soft warning threshold for `plan.yaml` first-task (root) or end-task (leaf)
/// counts so contributors archive completed tasks into `docs/plan-archive.yaml`
/// well before hitting the 64-port ceiling.
pub(crate) const PLAN_PORT_SOFT_LIMIT: usize = 48;

/// What lowers the counts. Archiving can add first tasks, and the preview does not
/// count them, so this check has to run again afterwards.
const PLAN_PORT_ADVICE: &str = "link open tasks, or preview which completed tasks can move with `dag-chart --file plan.yaml archive --to docs/plan-archive.yaml --prune-completed-deps --dry-run` and run `cargo xtask verify` again after the move (it can add first tasks)";

/// Hard port limit matching `symbiote-petri` `MAX_OUTPUT_PLACES` (`PlanFork`)
/// and `MAX_INPUT_PORTS` (`PlanJoin`).
pub(crate) const PLAN_PORT_HARD_LIMIT: usize = 64;

/// Root (first task) and leaf (end task) counts computed from `plan.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PlanPortCounts {
    /// Tasks with zero `depends_on` prerequisites (`PlanFork` outputs).
    pub(super) roots: usize,
    /// Tasks with zero dependents in `plan.yaml` (`PlanJoin` inputs).
    pub(super) leaves: usize,
}

/// Verify `plan.yaml` root and leaf counts stay within the 64-port ceiling and
/// warn on stderr whenever either count reaches the 48-task soft threshold.
pub(crate) fn check_plan_yaml_port_budget(repo_root: &Path) -> Result<(), String> {
    let plan_path = repo_root.join("plan.yaml");
    if !plan_path.is_file() {
        return Err(format!("missing plan manifest `{}`", plan_path.display()));
    }
    let content = fs::read_to_string(&plan_path)
        .map_err(|err| format!("failed to read `{}`: {err}", plan_path.display()))?;
    let warnings = evaluate_plan_port_budget(&plan_path, &content)?;
    for warning in warnings {
        eprintln!("verify: warning: {warning}");
    }
    Ok(())
}

pub(super) fn evaluate_plan_port_budget(
    plan_path: &Path,
    content: &str,
) -> Result<Vec<String>, String> {
    let counts = count_plan_yaml_ports(plan_path, content)?;
    let source = plan_path.display();
    if counts.roots > PLAN_PORT_HARD_LIMIT {
        return Err(format!(
            "plan manifest `{source}` has {} first tasks (roots), exceeding the PlanFork limit of {PLAN_PORT_HARD_LIMIT}; {PLAN_PORT_ADVICE}",
            counts.roots,
        ));
    }
    if counts.leaves > PLAN_PORT_HARD_LIMIT {
        return Err(format!(
            "plan manifest `{source}` has {} end tasks (leaves), exceeding the PlanJoin limit of {PLAN_PORT_HARD_LIMIT}; {PLAN_PORT_ADVICE}",
            counts.leaves,
        ));
    }
    let mut warnings = Vec::new();
    if counts.roots >= PLAN_PORT_SOFT_LIMIT {
        warnings.push(format!(
            "plan manifest `{source}` has {} first tasks (roots) (soft limit {PLAN_PORT_SOFT_LIMIT}/{PLAN_PORT_HARD_LIMIT}); before reaching the {PLAN_PORT_HARD_LIMIT}-port PlanFork limit, {PLAN_PORT_ADVICE}",
            counts.roots,
        ));
    }
    if counts.leaves >= PLAN_PORT_SOFT_LIMIT {
        warnings.push(format!(
            "plan manifest `{source}` has {} end tasks (leaves) (soft limit {PLAN_PORT_SOFT_LIMIT}/{PLAN_PORT_HARD_LIMIT}); before reaching the {PLAN_PORT_HARD_LIMIT}-port PlanJoin limit, {PLAN_PORT_ADVICE}",
            counts.leaves,
        ));
    }
    Ok(warnings)
}

pub(super) fn count_plan_yaml_ports(
    plan_path: &Path,
    content: &str,
) -> Result<PlanPortCounts, String> {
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
    let depends_on_key = Yaml::String("depends_on".to_owned());
    let source = plan_path.display();
    let mut task_ids: BTreeSet<TaskId> = BTreeSet::new();
    let mut dependent_targets: BTreeSet<String> = BTreeSet::new();
    let mut roots = 0usize;

    for (idx, item) in tasks.iter().enumerate() {
        let Some(map) = item.as_hash() else {
            return Err(format!("task entry #{idx} in `{source}` is not a YAML mapping"));
        };
        let Some(Yaml::String(raw_id)) = map.get(&id_key) else {
            return Err(format!("task entry #{idx} in `{source}` is missing string `id`"));
        };
        let id = TaskId::try_new(raw_id.clone()).map_err(|err| {
            format!("task entry #{idx} in `{source}` has invalid or empty `id` `{raw_id}`: {err}")
        })?;
        if !task_ids.insert(id.clone()) {
            return Err(format!("duplicate task `id` `{id}` in `{source}`"));
        }

        let mut dep_count = 0usize;
        if let Some(Yaml::Array(deps)) = map.get(&depends_on_key) {
            for dep in deps {
                let Yaml::String(dep_id) = dep else {
                    return Err(format!(
                        "task `{id}` in `{source}` has non-string `depends_on` entry"
                    ));
                };
                dep_count += 1;
                dependent_targets.insert(dep_id.clone());
            }
        }
        if dep_count == 0 {
            roots += 1;
        }
    }

    let leaves = task_ids.iter().filter(|id| !dependent_targets.contains(id.as_str())).count();
    Ok(PlanPortCounts { roots, leaves })
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/plan_ports.rs"]
mod proptests;
