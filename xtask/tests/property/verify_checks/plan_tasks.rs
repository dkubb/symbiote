use std::fs;

use proptest::prelude::*;

use super::read_plan_tasks;
use crate::domain::TaskId;
use crate::tests::TestTempDir;

proptest! {
    #[test]
    fn rejects_each_invalid_plan_task_shape(tag in "T-[A-Z]{2,8}") {
        let dir = TestTempDir::new("prop-plan-tasks").map_err(TestCaseError::fail)?;
        let path = dir.path.join("plan.yaml");
        let source_path = format!("`{}`", path.display());
        let error = read_plan_tasks(&path).expect_err("missing file should fail");
        prop_assert!(error.contains("failed to read") && error.contains("plan.yaml"));
        fs::write(&path, [0xff]).map_err(|err| TestCaseError::fail(err.to_string()))?;
        let error = read_plan_tasks(&path).expect_err("invalid UTF-8 should fail");
        prop_assert!(error.contains("failed to read") && error.contains("plan.yaml"));

        for (source, expected) in [
            ("tasks: [".to_owned(), "failed to parse YAML".to_owned()),
            (String::new(), "expected exactly one YAML document, found 0".to_owned()),
            ("tasks: []\n---\ntasks: []".to_owned(), "expected exactly one YAML document, found 2".to_owned()),
            (format!("[{tag}]"), "expected top-level YAML mapping".to_owned()),
            ("{}".to_owned(), "missing `tasks:` sequence".to_owned()),
            ("tasks: ~".to_owned(), "missing `tasks:` sequence".to_owned()),
            (format!("tasks: [{tag}]"), "task entry #0 is not a YAML mapping".to_owned()),
            (format!("baseline: {tag}\ntasks: []"), "top-level `baseline` is not supported".to_owned()),
            ("baseline: ~\ntasks: []".to_owned(), "top-level `baseline` is not supported".to_owned()),
            (format!("tasks: [{{title: {tag}}}]"), "task entry #0 is missing `id`".to_owned()),
            ("tasks: [{id: 42}]".to_owned(), "task entry #0 has non-string `id`".to_owned()),
            (format!("tasks: [{{id: '{tag}!'}}]"), format!("task entry #0 has invalid `id` `{tag}!`")),
            (format!("tasks: [{{id: '{tag} '}}]"), "expected an ID without surrounding whitespace".to_owned()),
            (format!("tasks: [{{id: {tag}}}, {{id: {tag}}}]"), format!("task entry #1 has duplicate task `id` `{tag}`")),
            (format!("tasks: [{{id: {tag}}}, {{id: main}}]"), "task entry #1 has the reserved `id` `main`".to_owned()),
            (format!("tasks: [{{id: {tag}, baseline_gates: ~}}]"), format!("task `{tag}` has unsupported `baseline_gates`")),
            (format!("tasks: [{{id: {tag}, depends_on: {{}}}}]"), format!("task `{tag}` has a `depends_on` value that is not a list")),
            (format!("tasks: [{{id: {tag}, depends_on: ~}}]"), format!("task `{tag}` has a `depends_on` value that is not a list")),
            (format!("tasks: [{{id: {tag}, depends_on: [null]}}]"), format!("task `{tag}` has non-string `depends_on` entry #0")),
            (format!("tasks: [{{id: {tag}, depends_on: ['!']}}]"), format!("task `{tag}` has invalid `depends_on` entry #0 `!`")),
            (format!("tasks: [{{id: {tag}, depends_on: [' B']}}, {{id: B}}]"), format!("task `{tag}` has invalid `depends_on` entry #0 ` B`")),
            (format!("tasks: [{{id: {tag}, depends_on: [B, B]}}, {{id: B}}]"), format!("task `{tag}` has duplicate `depends_on` entry `B`")),
            (format!("tasks: [{{id: {tag}, depends_on: [{tag}]}}]"), format!("task `{tag}` depends on itself")),
            (format!("tasks: [{{id: {tag}, depends_on: [main]}}]"), format!("task `{tag}` has unknown `depends_on` entry `main`")),
        ] {
            dir.write("plan.yaml", &source).map_err(TestCaseError::fail)?;
            let error = read_plan_tasks(&path).expect_err("invalid plan should fail");
            prop_assert!(error.contains(&source_path) && error.contains(&expected), "{:?}: {}", source, error);
            prop_assert!(!error.contains("dag-chart"));
        }

        dir.write("plan.yaml", &format!("tasks: [{{id: {tag}, depends_on: [B, A]}}, {{id: A}}, {{id: B, depends_on: []}}]"))
            .map_err(TestCaseError::fail)?;
        let tasks = read_plan_tasks(&path).map_err(TestCaseError::fail)?;
        let tasks = tasks.as_slice();
        prop_assert_eq!(tasks.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(), [tag.as_str(), "A", "B"]);
        prop_assert_eq!(tasks[0].depends_on.iter().map(TaskId::as_str).collect::<Vec<_>>(), ["B", "A"]);
        prop_assert!(tasks[1].depends_on.is_empty());
        prop_assert!(tasks[2].depends_on.is_empty());
    }
}
