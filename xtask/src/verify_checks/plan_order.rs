//! Check that `plan.yaml` keeps dag-chart's task and prerequisite order.

use std::collections::BTreeMap;
use std::path::Path;

use super::plan_tasks::{PlanTasks, read_plan_tasks};

const FORMAT_COMMAND: &str = "dag-chart --file plan.yaml fmt";

/// Verify the order of tasks and their `depends_on` lists in `plan.yaml`.
pub(crate) fn check_plan_yaml_order(repo_root: &Path) -> Result<(), String> {
    let plan_path = repo_root.join("plan.yaml");
    let tasks = read_plan_tasks(&plan_path)?;
    validate_plan_order(&tasks).map_err(|err| format!("`{}`: {err}", plan_path.display()))
}

pub(super) fn validate_plan_order(tasks: &PlanTasks) -> Result<(), String> {
    let tasks = tasks.as_slice();
    let mut unwritten: BTreeMap<_, _> =
        tasks.iter().map(|task| (&task.id, &task.depends_on)).collect();
    let mut order = Vec::with_capacity(tasks.len());
    while let Some((&blocked, _)) = unwritten.first_key_value() {
        // The first ready task in the map has the smallest ID in byte order.
        let next = unwritten
            .iter()
            .find(|(_, dependencies)| dependencies.iter().all(|dep| !unwritten.contains_key(dep)));
        let Some((&id, _)) = next else {
            return Err(format!("dependency cycle prevents ordering task `{blocked}`"));
        };
        order.push(id);
        unwritten.remove(id);
    }

    for (task, expected) in tasks.iter().zip(order) {
        if task.id != *expected {
            return Err(format!(
                "task `{}` is out of order: expected task `{expected}`. Run `{FORMAT_COMMAND}`",
                task.id
            ));
        }
    }
    for task in tasks {
        let mut sorted: Vec<_> = task.depends_on.iter().collect();
        sorted.sort_unstable();
        for (actual, expected) in task.depends_on.iter().zip(sorted) {
            if actual != expected {
                return Err(format!(
                    "task `{}` has `depends_on` out of order: found `{actual}`, expected `{expected}`. Run `{FORMAT_COMMAND}`",
                    task.id
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/plan_order.rs"]
mod proptests;
