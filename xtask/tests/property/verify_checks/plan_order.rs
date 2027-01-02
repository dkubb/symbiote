use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use proptest::prelude::*;

use super::{check_plan_yaml_order, validate_plan_order};
use crate::tests::TestTempDir;
use crate::verify_checks::plan_tasks::parse_plan_tasks;

fn render_plan(order: &[usize], names: &[String], dependencies: &[Vec<String>]) -> String {
    let mut yaml = String::from("tasks:\n");
    for &task in order {
        let _ = writeln!(
            yaml,
            "- id: {}\n  title: Task {task}\n  status: pending\n  depends_on: [{}]",
            names[task],
            dependencies[task].join(", ")
        );
    }
    yaml
}

fn validate_yaml(source: &str) -> Result<(), String> {
    let tasks = parse_plan_tasks(Path::new("plan.yaml"), source)?;
    validate_plan_order(&tasks)
}

proptest! {
    #[test]
    fn plan_order_matches_the_independent_topological_order_and_rejects_adjacent_swaps(
        // IDs of different length and case, so that only byte order gives this order.
        names in prop::collection::btree_set("T-[A-Za-z0-9]{1,3}", 4..=13),
        graph in prop::collection::vec((any::<u16>(), any::<u16>()), 12),
        swap_task in any::<usize>(),
        swap_dependency in 0usize..2,
    ) {
        let names: Vec<_> = names.into_iter().collect();
        let sink = names.len() - 1;
        let graph = &graph[..sink];
        let mut dependencies = vec![Vec::new(); sink + 1];
        let mut dependents = vec![Vec::new(); sink + 1];
        let mut indegree = vec![0; sink + 1];
        for (task, &(rank, mask)) in graph.iter().enumerate() {
            for (parent, &(parent_rank, _)) in graph.iter().enumerate() {
                // Edges always go forward in this generated ranking, independent of ID order.
                if (parent_rank, parent) < (rank, task) && mask & (1 << parent) != 0 {
                    dependencies[task].push(names[parent].clone());
                    dependents[parent].push(task);
                    indegree[task] += 1;
                }
            }
        }
        // Give the sink three distinct prerequisites so we can always swap a pair.
        for (parent, children) in dependents.iter_mut().take(3).enumerate() {
            dependencies[sink].push(names[parent].clone());
            children.push(sink);
            indegree[sink] += 1;
        }

        let mut ready: BTreeSet<_> = (0..=sink).filter(|&task| indegree[task] == 0).collect();
        let mut order = Vec::new();
        while let Some(task) = ready.pop_first() {
            order.push(task);
            for &dependent in &dependents[task] {
                indegree[dependent] -= 1;
                if indegree[dependent] == 0 {
                    ready.insert(dependent);
                }
            }
        }
        prop_assert_eq!(order.len(), dependencies.len());
        prop_assert_eq!(validate_yaml(&render_plan(&order, &names, &dependencies)), Ok(()));

        let dir = TestTempDir::new("prop-plan-order").map_err(TestCaseError::fail)?;
        prop_assert!(check_plan_yaml_order(&dir.path).is_err());

        let at = swap_task % (order.len() - 1);
        let expected = format!("task `{}` is out of order: expected task `{}`", names[order[at + 1]], names[order[at]]);
        order.swap(at, at + 1);
        dir.write("plan.yaml", &render_plan(&order, &names, &dependencies)).map_err(TestCaseError::fail)?;
        let result = check_plan_yaml_order(&dir.path);
        prop_assert!(result.is_err_and(|err| err.contains("plan.yaml") && err.contains(&expected) && err.contains(super::FORMAT_COMMAND)));
        order.swap(at, at + 1);

        let deps = &mut dependencies[sink];
        let at = swap_dependency;
        let expected = format!("found `{}`, expected `{}`", deps[at + 1], deps[at]);
        deps.swap(at, at + 1);
        let result = validate_yaml(&render_plan(&order, &names, &dependencies));
        prop_assert!(result.is_err_and(|err| err.contains(&expected) && err.contains(super::FORMAT_COMMAND)));
    }

    #[test]
    fn plan_order_reports_a_cycle_before_a_misplaced_root(tag in "[A-Z]{2,5}") {
        let yaml = format!(
            "tasks: [{{id: T-{tag}-Z}}, {{id: T-{tag}-A}}, {{id: T-{tag}-B, depends_on: [T-{tag}-C]}}, {{id: T-{tag}-C, depends_on: [T-{tag}-B]}}]"
        );
        let expected = format!("dependency cycle prevents ordering task `T-{tag}-B`");
        prop_assert_eq!(validate_yaml(&yaml), Err(expected));
    }
}
