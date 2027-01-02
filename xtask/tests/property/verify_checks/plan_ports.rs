use std::fmt::Write as _;
use std::path::Path;

use proptest::prelude::*;

use super::{
    PLAN_PORT_HARD_LIMIT, PLAN_PORT_SOFT_LIMIT, PlanPortCounts, check_plan_yaml_port_budget,
    count_plan_yaml_ports, evaluate_plan_port_budget,
};
use crate::tests::TestTempDir;
use crate::verify_checks::plan_tasks::parse_plan_tasks;

fn build_fan_in_plan(tag: &str, roots: usize) -> String {
    let mut out = String::from("tasks:\n");
    for i in 0..roots {
        let _ = writeln!(out, "- id: T-{tag}-R{i}\n  status: completed");
    }
    let _ = writeln!(out, "- id: T-{tag}-SINK\n  status: pending\n  depends_on:");
    for i in 0..roots {
        let _ = writeln!(out, "  - T-{tag}-R{i}");
    }
    out
}

fn build_fan_out_plan(tag: &str, leaves: usize) -> String {
    let mut out = format!("tasks:\n- id: T-{tag}-BASE\n  status: completed\n");
    for i in 0..leaves {
        let _ = writeln!(
            out,
            "- id: T-{tag}-L{i}\n  status: completed\n  depends_on:\n  - T-{tag}-BASE"
        );
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn port_budget_classifies_below_soft_warning_and_above_hard_bounds(
        tag in "[A-Z]{2,5}",
        below_offset in 1usize..=8,
        warn_offset in 0usize..=(PLAN_PORT_HARD_LIMIT - PLAN_PORT_SOFT_LIMIT),
        over_offset in 1usize..=4,
    ) {
        let plan_path = Path::new("plan.yaml");
        let below_count = PLAN_PORT_SOFT_LIMIT - below_offset;
        let warn_count = PLAN_PORT_SOFT_LIMIT + warn_offset;
        let over_count = PLAN_PORT_HARD_LIMIT + over_offset;

        // Below soft limit: exact counts and zero warnings.
        let ok_roots = parse_plan_tasks(plan_path, &build_fan_in_plan(&tag, below_count)).map_err(TestCaseError::fail)?;
        let ok_counts = count_plan_yaml_ports(&ok_roots);
        prop_assert_eq!(ok_counts, PlanPortCounts { roots: below_count, leaves: 1 });
        let ok_warnings =
            evaluate_plan_port_budget(plan_path, &ok_roots).map_err(TestCaseError::fail)?;
        prop_assert!(ok_warnings.is_empty());

        // Within soft warning window [48, 64]: succeeds with clear warning naming count & archive.
        let warn_roots = parse_plan_tasks(plan_path, &build_fan_in_plan(&tag, warn_count)).map_err(TestCaseError::fail)?;
        let root_warnings =
            evaluate_plan_port_budget(plan_path, &warn_roots).map_err(TestCaseError::fail)?;
        prop_assert_eq!(root_warnings.len(), 1);
        let expected_root = format!("{warn_count} first tasks (roots)");
        prop_assert!(root_warnings[0].contains(&expected_root));
        prop_assert!(root_warnings[0].contains("docs/plan-archive.yaml"));

        let warn_leaves = parse_plan_tasks(plan_path, &build_fan_out_plan(&tag, warn_count)).map_err(TestCaseError::fail)?;
        let leaf_warnings =
            evaluate_plan_port_budget(plan_path, &warn_leaves).map_err(TestCaseError::fail)?;
        prop_assert_eq!(leaf_warnings.len(), 1);
        let expected_leaf = format!("{warn_count} end tasks (leaves)");
        prop_assert!(leaf_warnings[0].contains(&expected_leaf));
        prop_assert!(leaf_warnings[0].contains("docs/plan-archive.yaml"));

        // Above hard limit (> 64): fails closed for both roots and leaves.
        let over_roots = parse_plan_tasks(plan_path, &build_fan_in_plan(&tag, over_count)).map_err(TestCaseError::fail)?;
        let over_roots_err = evaluate_plan_port_budget(plan_path, &over_roots);
        prop_assert!(over_roots_err.as_ref().is_err_and(|m| m.contains("PlanFork")));

        let over_leaves = parse_plan_tasks(plan_path, &build_fan_out_plan(&tag, over_count)).map_err(TestCaseError::fail)?;
        let over_leaves_err = evaluate_plan_port_budget(plan_path, &over_leaves);
        prop_assert!(over_leaves_err.as_ref().is_err_and(|m| m.contains("PlanJoin")));

        let dir = TestTempDir::new("prop-plan-ports").map_err(TestCaseError::fail)?;
        prop_assert!(check_plan_yaml_port_budget(&dir.path).is_err());
        for (yaml, accepted) in [
            (build_fan_in_plan(&tag, below_count), true),
            (build_fan_out_plan(&tag, warn_count), true),
            (build_fan_out_plan(&tag, over_count), false),
        ] {
            dir.write("plan.yaml", &yaml).map_err(TestCaseError::fail)?;
            prop_assert_eq!(check_plan_yaml_port_budget(&dir.path).is_ok(), accepted);
        }
    }
}
