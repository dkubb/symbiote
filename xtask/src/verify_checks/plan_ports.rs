//! `plan.yaml` root (`PlanFork`) and leaf (`PlanJoin`) port-budget ratchet.
//!
//! Warns at the 48-task soft threshold and fails closed above the 64-port
//! `symbiote-petri` ceiling (`MAX_OUTPUT_PLACES` / `MAX_INPUT_PORTS`).

use std::collections::BTreeSet;
use std::path::Path;

use super::plan_tasks::{PlanTasks, read_plan_tasks};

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
    let tasks = read_plan_tasks(&plan_path)?;
    let warnings = evaluate_plan_port_budget(&plan_path, &tasks)?;
    for warning in warnings {
        eprintln!("verify: warning: {warning}");
    }
    Ok(())
}

pub(super) fn evaluate_plan_port_budget(
    plan_path: &Path,
    tasks: &PlanTasks,
) -> Result<Vec<String>, String> {
    let counts = count_plan_yaml_ports(tasks);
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

pub(super) fn count_plan_yaml_ports(tasks: &PlanTasks) -> PlanPortCounts {
    let tasks = tasks.as_slice();
    let prerequisites: BTreeSet<_> = tasks.iter().flat_map(|task| &task.depends_on).collect();
    let roots = tasks.iter().filter(|task| task.depends_on.is_empty()).count();
    let leaves = tasks.len() - prerequisites.len();
    PlanPortCounts { roots, leaves }
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/plan_ports.rs"]
mod proptests;
