use std::path::Path;

use super::{RatchetVerifyCheck, TempDir, run_all};
use crate::verify_checks::plan_order::{check_plan_yaml_order, validate_plan_order};
use crate::verify_checks::plan_tasks::parse_plan_tasks;

#[test]
fn reports_cycles_before_task_order_and_task_order_before_prerequisite_order() -> Result<(), String>
{
    for (source, expected) in [
        (
            "tasks: [{id: B, depends_on: [C]}, {id: C, depends_on: [B]}]",
            "dependency cycle prevents ordering task `B`",
        ),
        (
            "tasks: [{id: Z}, {id: A}, {id: B, depends_on: [C]}, {id: C, depends_on: [B]}]",
            "dependency cycle prevents ordering task `B`",
        ),
        (
            "tasks: [{id: C, depends_on: [B, A]}, {id: B}, {id: A}]",
            "task `C` is out of order: expected task `A`. Run `dag-chart --file plan.yaml fmt`",
        ),
        (
            "tasks: [{id: T10}, {id: T2}, {id: Z, depends_on: [T2, T10]}]",
            "task `Z` has `depends_on` out of order: found `T2`, expected `T10`. Run `dag-chart --file plan.yaml fmt`",
        ),
    ] {
        let tasks = parse_plan_tasks(Path::new("plan.yaml"), source)?;
        assert_eq!(validate_plan_order(&tasks), Err(expected.to_owned()), "{source}");
    }
    Ok(())
}

#[test]
fn accepts_canonical_plan_order() -> Result<(), String> {
    for source in [
        "tasks: []",
        "tasks: [{id: B, git_prerequisites: [{id: A, revision: 0123456789012345678901234567890123456789, first_consumer: 0123456789012345678901234567890123456789}]}, {id: A, depends_on: [B]}, {id: C}]",
        "tasks: [{id: T10}, {id: T2}, {id: a}, {id: z, depends_on: [T10, T2, a]}]",
    ] {
        let tasks = parse_plan_tasks(Path::new("plan.yaml"), source)?;
        assert_eq!(validate_plan_order(&tasks), Ok(()), "{source}");
    }
    Ok(())
}

#[test]
fn run_all_refuses_a_plan_in_the_wrong_order() -> Result<(), String> {
    let dir = TempDir::new("plan-order")?;
    let run = || run_all(&dir.path, Some(RatchetVerifyCheck::PlanYamlOrder));

    dir.write("plan.yaml", "tasks: [{id: A, depends_on: ~}]")?;
    let error = run().expect_err("an unreadable plan should fail");
    assert!(error.contains("not a list") && !error.contains("dag-chart"), "{error}");

    dir.write("plan.yaml", "tasks: [{id: B}, {id: A}]")?;
    let error = run().expect_err("the wrong task order should fail");
    assert!(error.contains("plan.yaml`: task `B` is out of order"), "{error}");

    dir.write("plan.yaml", "tasks: [{id: A}, {id: B}]")?;
    assert_eq!(run(), Ok(()));
    Ok(())
}

#[test]
fn accepts_the_repository_plan_order() -> Result<(), String> {
    check_plan_yaml_order(&Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}
