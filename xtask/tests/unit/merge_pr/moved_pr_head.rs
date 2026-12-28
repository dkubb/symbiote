use super::{
    BASE_CHECK_RUNS_API, BASE_SHA, BASE_STATUS_API, CommandOutput, CommandRunner, HEAD_SHA,
    MockRunner, OTHER_SHA, PASSING_CHECK_RUNS_JSON, PASSING_STATUS_JSON, Path, RANGE_BASE_HEAD,
    merge_ff_prefix, ok_out, run_with_runner, s, valid_pr_json,
};

struct MovingHead {
    script: MockRunner,
    head: &'static str,
    pushed: bool,
}

impl CommandRunner for MovingHead {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        match (program, args) {
            ("gh", ["api", BASE_STATUS_API]) => self.head = OTHER_SHA,
            ("git", ["ls-remote", "origin", "refs/pull/12/head"]) => {
                return Ok(ok_out(&format!("{}\trefs/pull/12/head\n", self.head)));
            }
            ("git", ["push", ..]) => self.pushed = true,
            _ => {}
        }
        self.script.run(program, args, cwd)
    }
}

/// Known flaw: `T-BUG-MERGE-PR-PUSHES-REPLACED-HEAD`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "pushed the old PR head after the contributor replaced it")]
fn refuses_to_push_a_head_replaced_during_ancestor_checks() {
    let pr = valid_pr_json(12, "main", "dkubb/add/feature", HEAD_SHA, "");
    let view = ["pr", "view", "12", "--json", super::super::PR_VIEW_JSON_FIELDS];
    let mut steps = merge_ff_prefix(&pr, &view);
    let push = format!("{HEAD_SHA}:refs/heads/main");
    let push_args = ["push", "origin", &push];
    let tail: Vec<super::MockStep<'_>> = vec![
        ("git", &["rev-list", "--merges", "--parents", RANGE_BASE_HEAD], ok_out("")),
        ("git", &["rev-list", RANGE_BASE_HEAD], ok_out(HEAD_SHA)),
        ("gh", &["api", BASE_CHECK_RUNS_API], ok_out(PASSING_CHECK_RUNS_JSON)),
        ("gh", &["api", BASE_STATUS_API], ok_out(PASSING_STATUS_JSON)),
        (
            "git",
            &["ls-remote", "origin", "refs/heads/main"],
            ok_out(&format!("{BASE_SHA}\trefs/heads/main\n")),
        ),
        ("git", &push_args, ok_out("")),
        ("git", &["fetch", "--prune", "origin"], ok_out("")),
        ("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], ok_out("feature")),
    ];
    steps.extend(tail);
    let mut runner = MovingHead { script: MockRunner::new(steps), head: HEAD_SHA, pushed: false };
    let result = run_with_runner(Path::new("."), &s(&["12"]), &mut runner);
    assert_eq!(runner.head, OTHER_SHA);
    if runner.pushed {
        runner.script.assert_drained();
        assert!(result.is_ok(), "{result:?}");
    }
    assert!(!runner.pushed, "pushed the old PR head after the contributor replaced it");
    assert!(result.is_err());
}
