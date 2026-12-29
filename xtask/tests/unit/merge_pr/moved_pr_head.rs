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
            ("git", ["ls-remote", "origin", "refs/heads/main", "refs/pull/12/head"]) => {
                return Ok(ok_out(&format!(
                    "{BASE_SHA}\trefs/heads/main\n{}\trefs/pull/12/head\n",
                    self.head
                )));
            }
            ("git", ["push", ..]) => self.pushed = true,
            _ => {}
        }
        self.script.run(program, args, cwd)
    }
}

#[test]
fn refuses_to_push_a_head_replaced_during_ancestor_checks() -> Result<(), String> {
    let pr = valid_pr_json(12, "main", "dkubb/add/feature", HEAD_SHA, "");
    let view = ["pr", "view", "12", "--json", super::super::PR_VIEW_JSON_FIELDS];
    let mut steps = merge_ff_prefix(&pr, &view);
    let tail: Vec<super::MockStep<'_>> = vec![
        ("git", &["rev-list", "--merges", "--parents", RANGE_BASE_HEAD], ok_out("")),
        ("git", &["rev-list", RANGE_BASE_HEAD], ok_out(HEAD_SHA)),
        ("gh", &["api", BASE_CHECK_RUNS_API], ok_out(PASSING_CHECK_RUNS_JSON)),
        ("gh", &["api", BASE_STATUS_API], ok_out(PASSING_STATUS_JSON)),
    ];
    steps.extend(tail);
    let mut runner = MovingHead { script: MockRunner::new(steps), head: HEAD_SHA, pushed: false };
    let err = run_with_runner(Path::new("."), &s(&["12"]), &mut runner)
        .err()
        .ok_or("replaced PR head must be rejected before push")?;
    runner.script.assert_drained();
    assert_eq!(runner.head, OTHER_SHA);
    assert!(!runner.pushed, "pushed the old PR head after the contributor replaced it");
    assert!(err.contains("PR #12 has a new head"), "unexpected error: {err}");
    assert!(err.contains(OTHER_SHA), "unexpected error: {err}");
    assert!(err.contains(HEAD_SHA), "unexpected error: {err}");
    assert!(
        err.contains(
            "When its checks pass, run `cargo xtask merge-pr 12 --base main --remote origin` again."
        ),
        "unexpected error: {err}"
    );
    Ok(())
}
