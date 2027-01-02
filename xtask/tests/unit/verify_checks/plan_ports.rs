use std::fmt::Write as _;
use std::path::Path;

use super::*;
use crate::verify_checks::plan_tasks::parse_plan_tasks;

fn build_fan_in_plan(roots: usize) -> String {
    let mut out = String::from("tasks:\n");
    for i in 0..roots {
        let _ = writeln!(out, "- id: T-ROOT-{i}\n  status: completed");
    }
    out.push_str("- id: T-SINK\n  status: pending\n  depends_on:\n");
    for i in 0..roots {
        let _ = writeln!(out, "  - T-ROOT-{i}");
    }
    out
}

fn build_fan_out_plan(leaves: usize) -> String {
    let mut out = String::from("tasks:\n- id: T-BASE\n  status: completed\n");
    for i in 0..leaves {
        let _ = writeln!(out, "- id: T-LEAF-{i}\n  status: completed\n  depends_on:\n  - T-BASE");
    }
    out
}

fn build_disconnected_plan(count: usize) -> String {
    let mut out = String::from("tasks:\n");
    for i in 0..count {
        let _ = writeln!(out, "- id: T-ISO-{i}\n  status: completed");
    }
    out
}

#[test]
fn plan_port_budget_counts_roots_and_leaves_and_warns_at_soft_limit() -> Result<(), String> {
    let plan_path = Path::new("plan.yaml");

    let empty = parse_plan_tasks(plan_path, "tasks: []")?;

    // Empty plan has 0 roots and 0 leaves and produces no warnings.
    assert_eq!(count_plan_yaml_ports(&empty), PlanPortCounts { roots: 0, leaves: 0 });
    assert_eq!(evaluate_plan_port_budget(plan_path, &empty)?, Vec::<String>::new());

    // Below soft threshold (47 roots and 47 leaves): zero warnings.
    let below_soft =
        parse_plan_tasks(plan_path, &build_disconnected_plan(PLAN_PORT_SOFT_LIMIT - 1))?;
    assert_eq!(
        count_plan_yaml_ports(&below_soft),
        PlanPortCounts { roots: PLAN_PORT_SOFT_LIMIT - 1, leaves: PLAN_PORT_SOFT_LIMIT - 1 }
    );
    assert_eq!(evaluate_plan_port_budget(plan_path, &below_soft)?, Vec::<String>::new());

    // Exactly at soft threshold on leaves only (1 root, 48 leaves): single PlanJoin warning.
    let soft_leaves = parse_plan_tasks(plan_path, &build_fan_out_plan(PLAN_PORT_SOFT_LIMIT))?;
    let leaf_warnings = evaluate_plan_port_budget(plan_path, &soft_leaves)?;
    assert_eq!(leaf_warnings.len(), 1);
    assert!(
        leaf_warnings[0].contains("48 end tasks (leaves)")
            && leaf_warnings[0].contains("48/64")
            && leaf_warnings[0].contains("docs/plan-archive.yaml"),
        "unexpected leaf warning: {leaf_warnings:?}"
    );

    // Exactly at soft threshold on roots only (48 roots, 1 leaf): single PlanFork warning.
    let soft_roots = parse_plan_tasks(plan_path, &build_fan_in_plan(PLAN_PORT_SOFT_LIMIT))?;
    let root_warnings = evaluate_plan_port_budget(plan_path, &soft_roots)?;
    assert_eq!(root_warnings.len(), 1);
    assert!(
        root_warnings[0].contains("48 first tasks (roots)")
            && root_warnings[0].contains("48/64")
            && root_warnings[0].contains("docs/plan-archive.yaml"),
        "unexpected root warning: {root_warnings:?}"
    );

    // At hard limit (64 roots and 64 leaves): still passes with both warnings.
    let at_hard = parse_plan_tasks(plan_path, &build_disconnected_plan(PLAN_PORT_HARD_LIMIT))?;
    let both_warnings = evaluate_plan_port_budget(plan_path, &at_hard)?;
    assert_eq!(both_warnings.len(), 2);
    assert!(both_warnings[0].contains("64 first tasks (roots)"));
    assert!(both_warnings[1].contains("64 end tasks (leaves)"));

    let dir = TempDir::new("plan-ports-ok")?;
    dir.write("plan.yaml", "tasks: []")?;
    assert_eq!(check_plan_yaml_port_budget(&dir.path), Ok(()));
    dir.write("plan.yaml", &build_fan_out_plan(PLAN_PORT_SOFT_LIMIT))?;
    assert_eq!(check_plan_yaml_port_budget(&dir.path), Ok(()));

    Ok(())
}

#[test]
fn plan_port_budget_fails_closed_above_hard_limit() -> Result<(), String> {
    let plan_path = Path::new("plan.yaml");

    // 65 roots (1 leaf) exceeds PlanFork hard limit.
    let too_many_roots = parse_plan_tasks(plan_path, &build_fan_in_plan(PLAN_PORT_HARD_LIMIT + 1))?;
    let root_err = evaluate_plan_port_budget(plan_path, &too_many_roots)
        .err()
        .ok_or("expected >64 roots to fail")?;
    assert!(
        root_err.contains("65 first tasks (roots)")
            && root_err.contains("PlanFork")
            && root_err.contains("docs/plan-archive.yaml"),
        "{root_err}"
    );

    // 65 leaves (1 root) exceeds PlanJoin hard limit.
    let too_many_leaves =
        parse_plan_tasks(plan_path, &build_fan_out_plan(PLAN_PORT_HARD_LIMIT + 1))?;
    let leaf_err = evaluate_plan_port_budget(plan_path, &too_many_leaves)
        .err()
        .ok_or("expected >64 leaves to fail")?;
    assert!(
        leaf_err.contains("65 end tasks (leaves)")
            && leaf_err.contains("PlanJoin")
            && leaf_err.contains("docs/plan-archive.yaml"),
        "{leaf_err}"
    );

    let dir = TempDir::new("plan-ports-refused")?;
    let missing = check_plan_yaml_port_budget(&dir.path).expect_err("a missing plan should fail");
    assert!(missing.contains("failed to read"), "{missing}");
    dir.write("plan.yaml", &build_fan_out_plan(PLAN_PORT_HARD_LIMIT + 1))?;
    let refused = check_plan_yaml_port_budget(&dir.path).expect_err("65 leaves should fail");
    assert!(refused.contains("PlanJoin"), "{refused}");
    Ok(())
}
