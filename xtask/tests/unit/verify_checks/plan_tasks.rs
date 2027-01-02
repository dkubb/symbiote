use std::fs;
use std::path::Path;

use super::TempDir;
use crate::verify_checks::plan_tasks::{parse_plan_tasks, read_plan_tasks};

#[test]
fn rejects_invalid_plan_tasks_with_their_location() {
    let path = Path::new("plan.yaml");
    for (source, expected) in [
        ("tasks: [", "failed to parse YAML"),
        ("", "expected exactly one YAML document, found 0"),
        ("tasks: []\n---\ntasks: []", "expected exactly one YAML document, found 2"),
        ("[A]", "expected top-level YAML mapping"),
        ("{}", "missing `tasks:` sequence"),
        ("tasks: 42", "missing `tasks:` sequence"),
        ("tasks: [A]", "task entry #0 is not a YAML mapping"),
        ("baseline: {id: trunk}\ntasks: []", "top-level `baseline` is not supported"),
        ("baseline: ~\ntasks: []", "top-level `baseline` is not supported"),
        ("tasks: [{}]", "task entry #0 is missing `id`"),
        ("tasks: [{id: 42}]", "task entry #0 has non-string `id`"),
        ("tasks: [{id: ' ' }]", "task entry #0 has invalid `id` ` `"),
        ("tasks: [{id: ' A'}]", "expected an ID without surrounding whitespace"),
        ("tasks: [{id: A}, {id: A}]", "task entry #1 has duplicate task `id` `A`"),
        ("tasks: [{id: main}]", "task entry #0 has the reserved `id` `main`"),
        ("tasks: [{id: A, baseline_gates: []}]", "task `A` has unsupported `baseline_gates`"),
        ("tasks: [{id: A, depends_on: B}]", "task `A` has a `depends_on` value that is not a list"),
        ("tasks: [{id: A, depends_on: ~}]", "task `A` has a `depends_on` value that is not a list"),
        ("tasks: [{id: A, depends_on: [42]}]", "task `A` has non-string `depends_on` entry #0"),
        ("tasks: [{id: A, depends_on: ['!']}]", "task `A` has invalid `depends_on` entry #0 `!`"),
        (
            "tasks: [{id: A, depends_on: [' B']}, {id: B}]",
            "task `A` has invalid `depends_on` entry #0 ` B`",
        ),
        (
            "tasks: [{id: A, depends_on: [B, B]}, {id: B}]",
            "task `A` has duplicate `depends_on` entry `B`",
        ),
        ("tasks: [{id: A, depends_on: [A]}]", "task `A` depends on itself"),
        ("tasks: [{id: A, depends_on: [main]}]", "task `A` has unknown `depends_on` entry `main`"),
    ] {
        let error = parse_plan_tasks(path, source).expect_err("invalid plan should fail");
        assert!(error.contains("`plan.yaml`") && error.contains(expected), "{source:?}: {error}");
        assert!(!error.contains("dag-chart"));
    }
}

#[test]
fn reads_plan_tasks_in_file_order_and_reports_read_errors() -> Result<(), String> {
    let dir = TempDir::new("plan-tasks")?;
    let path = dir.path.join("plan.yaml");
    let error = read_plan_tasks(&path).expect_err("missing file should fail");
    assert!(error.contains("failed to read") && error.contains("plan.yaml"));
    fs::write(&path, [0xff]).map_err(|err| err.to_string())?;
    let error = read_plan_tasks(&path).expect_err("invalid UTF-8 should fail");
    assert!(error.contains("failed to read") && error.contains("plan.yaml"));

    dir.write("plan.yaml", "tasks: [{id: A, depends_on: ~}]")?;
    let error = read_plan_tasks(&path).expect_err("null dependencies should fail");
    assert!(error.contains("not a list"), "{error}");

    dir.write(
        "plan.yaml",
        "tasks: [{id: C, depends_on: [B, A]}, {id: A}, {id: B, depends_on: []}]",
    )?;
    let tasks = read_plan_tasks(&path)?;
    let tasks = tasks.as_slice();
    assert_eq!(tasks.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(), ["C", "A", "B"]);
    assert_eq!(
        tasks[0].depends_on.iter().map(crate::domain::TaskId::as_str).collect::<Vec<_>>(),
        ["B", "A"]
    );
    assert_eq!(tasks[1].depends_on, []);
    assert_eq!(tasks[2].depends_on, []);
    Ok(())
}
