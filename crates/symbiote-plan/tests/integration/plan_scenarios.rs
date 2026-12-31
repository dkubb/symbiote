//! Behavioral scenario tests bound 1:1 to `spec/features/plan.feature`.

#![forbid(unsafe_code)]

use core::str::FromStr;
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::PathBuf;

use symbiote_kernel::CapabilityId;
use symbiote_petri::{
    ColoredToken, GuardTag, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PortKind,
    TransitionBody, TransitionId,
};
use symbiote_plan::{
    BoundGate, BoundGatePass, BoundTask, CAP_PLAN_FORK, CAP_PLAN_JOIN, CompileError, CompileMode,
    CompiledBudget, CompiledBudgetError, CompiledPlan, FIRST_TASK_CAPABILITY_ID, JoinedLeaves,
    LAST_TASK_CAPABILITY_ID, MAX_COMPILED_PLAN_TICKS, MAX_PLAN_TASKS, MaxTaskTries,
    PETRI_MAX_TRANSITIONS, PLAN_COMPLETION_TICKS, PLAN_FIRST_TASK_CAP, PLAN_LAST_TASK_CAP,
    PLAN_TRANSITION_LIFECYCLE_TICKS, PlanFilter, PlanParseError, PlanStepKind, PlanTask, PlanYaml,
    TaskAssignee, TaskAttempt, TaskBinding, TaskBindingBody, TaskBindingError, TaskBranch,
    TaskDescription, TaskGraph, TaskGraphError, TaskId, TaskStatus, TaskTitle, TaskTryNumber,
    TaskWorktreePath, parse_plan_yaml, task_capability_raw,
};
type TestResult = Result<(), Box<dyn Error>>;

fn fire_topologically(compiled: &CompiledPlan) -> Result<(), Box<dyn Error>> {
    let wf = compiled.workflow();
    let guard = GuardTag::const_new::<1>();
    let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, guard));
    for (next_event, tr) in (2u64..).zip(wf.net().transitions().iter()) {
        let picks = vec![0usize; tr.inputs().len()];
        let out_tok = ColoredToken::new(next_event, next_event * 10, guard);
        let outcome = wf.fire(&marking, tr.id(), &picks, &out_tok)?;
        marking = outcome.marking().clone();
    }

    assert_eq!(marking.count_at(wf.exit()), 1);
    let total_tokens: usize = wf.net().places().iter().map(|&p| marking.count_at(p)).sum();
    assert_eq!(total_tokens, 1);
    Ok(())
}

/// Scenario `@PLAN-01`: Plan domain wrappers and closed sets enforce bounds and wire values.
#[test]
fn plan_01_domain_wrappers_and_closed_sets_enforce_bounds() -> TestResult {
    assert_eq!(PlanYaml::try_new("tasks: []".to_owned())?.as_str(), "tasks: []");
    assert!(PlanYaml::try_new(String::new()).is_err());

    assert_eq!(TaskId::try_new("  T-PLAN_1.0/a  ".to_owned())?.as_str(), "T-PLAN_1.0/a");
    assert!(TaskId::try_new("bad space".to_owned()).is_err());
    assert!(TaskId::try_new("x".repeat(129)).is_err());

    assert_eq!(TaskTitle::try_new("  Compile plan  ".to_owned())?.as_str(), "Compile plan");
    assert!(TaskTitle::try_new("a\nb".to_owned()).is_err());
    assert_eq!(
        TaskDescription::try_new("  Line 1\nLine 2  ".to_owned())?.as_str(),
        "Line 1\nLine 2"
    );
    assert_eq!(TaskBranch::try_new("  dkubb/add/plan  ".to_owned())?.as_str(), "dkubb/add/plan");
    assert_eq!(TaskBranch::try_new("feat: a # b".to_owned())?.as_str(), "feat: a # b");
    assert_eq!(
        TaskDescription::try_new("x\0\u{0085}\u{2028}\u{2029}y".to_owned())?.as_str(),
        "x\0\u{0085}\u{2028}\u{2029}y"
    );
    assert_eq!(
        TaskWorktreePath::try_new("  worktrees/plan  ".to_owned())?.as_str(),
        "worktrees/plan"
    );
    assert_eq!(TaskAssignee::try_new("  worker-plan  ".to_owned())?.as_str(), "worker-plan");
    assert_eq!(MaxTaskTries::DEFAULT.as_u8(), 3);
    let first_attempt = TaskAttempt::try_new(TaskTryNumber::FIRST, MaxTaskTries::DEFAULT)?;
    let second_attempt =
        TaskAttempt::try_new(TaskTryNumber::try_from_u8(2).ok_or("try 2")?, MaxTaskTries::DEFAULT)?;
    assert!(first_attempt.is_first_try());
    assert!(!second_attempt.is_first_try());
    #[cfg(feature = "serde")]
    {
        assert!(serde_json::from_str::<TaskAttempt>("[1, 2]").is_err());
        let encoded = serde_json::to_string(&first_attempt)?;
        assert_eq!(serde_json::from_str::<TaskAttempt>(&encoded)?, first_attempt);
    }

    assert_eq!(
        TaskStatus::members().iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        vec!["pending", "active", "completed", "error"]
    );
    assert_eq!(
        PlanFilter::members().iter().map(|f| f.as_str()).collect::<Vec<_>>(),
        vec!["all", "runnable", "pending_only"]
    );
    assert_eq!(
        PlanStepKind::members().iter().map(|k| k.as_str()).collect::<Vec<_>>(),
        vec!["plan_fork", "task", "gate", "gate_pass", "plan_join", "gate_trial"]
    );
    for (idx, &status) in TaskStatus::members().iter().enumerate() {
        assert_eq!(TaskStatus::verus_from_index(idx), Some(status));
        assert_eq!(TaskStatus::parse(status.as_str()), Ok(status));
    }
    for (idx, &filter) in PlanFilter::members().iter().enumerate() {
        assert_eq!(PlanFilter::verus_from_index(idx), Some(filter));
        assert_eq!(PlanFilter::parse(filter.as_str()), Ok(filter));
    }
    for (idx, &kind) in PlanStepKind::members().iter().enumerate() {
        assert_eq!(PlanStepKind::verus_from_index(idx), Some(kind));
        assert_eq!(PlanStepKind::parse(kind.as_str()), Ok(kind));
    }
    Ok(())
}

/// Scenario `@PLAN-02`: `TaskGraph` rejects duplicate IDs, self-dependencies, unknown dependencies, and cycles.
#[test]
fn plan_02_task_graph_rejects_invalid_dag_structures() -> TestResult {
    let mk = |id: &str, deps: &[&str]| -> Result<PlanTask, Box<dyn Error>> {
        let mut dep_ids = Vec::with_capacity(deps.len());
        for d in deps {
            dep_ids.push(TaskId::from_str(d)?);
        }
        Ok(PlanTask::new(TaskId::from_str(id)?, TaskTitle::from_str(id)?, TaskStatus::Pending)
            .with_depends_on(dep_ids))
    };

    assert_eq!(
        TaskGraph::try_new(vec![mk("T-1", &[])?, mk("T-1", &[])?]),
        Err(TaskGraphError::DuplicateTaskId(TaskId::from_str("T-1")?))
    );
    assert_eq!(
        TaskGraph::try_new(vec![mk("T-1", &["T-1"])?]),
        Err(TaskGraphError::SelfDependency(TaskId::from_str("T-1")?))
    );
    assert_eq!(
        TaskGraph::try_new(vec![mk("T-1", &[])?, mk("T-2", &["T-1", "T-1"])?]),
        Err(TaskGraphError::DuplicateDependency {
            task_id: TaskId::from_str("T-2")?,
            dependency: TaskId::from_str("T-1")?,
        })
    );
    assert_eq!(
        TaskGraph::try_new(vec![mk("T-2", &["T-MISSING"])?]),
        Err(TaskGraphError::UnknownDependency {
            task_id: TaskId::from_str("T-2")?,
            dependency: TaskId::from_str("T-MISSING")?,
        })
    );
    assert_eq!(
        TaskGraph::try_new(vec![mk("T-B", &["T-A"])?, mk("T-A", &["T-B"])?]),
        Err(TaskGraphError::CycleDetected {
            cycle_members: vec![TaskId::from_str("T-A")?, TaskId::from_str("T-B")?],
        })
    );
    assert_eq!(
        TaskGraph::try_new(vec![
            mk("T-PREP", &[])?,
            mk("T-A", &["T-PREP", "T-B"])?,
            mk("T-B", &["T-A"])?,
            mk("T-WAIT", &["T-B"])?,
        ]),
        Err(TaskGraphError::CycleDetected {
            cycle_members: vec![TaskId::from_str("T-A")?, TaskId::from_str("T-B")?],
        })
    );
    assert_eq!(
        TaskGraph::try_new(vec![
            mk("T-A", &["T-B"])?,
            mk("T-B", &["T-A"])?,
            mk("T-C", &["T-B"])?,
            mk("T-D", &["T-C"])?,
            mk("T-E", &["T-D", "T-F"])?,
            mk("T-F", &["T-E"])?,
        ]),
        Err(TaskGraphError::CycleDetected {
            cycle_members: vec![
                TaskId::from_str("T-A")?,
                TaskId::from_str("T-B")?,
                TaskId::from_str("T-E")?,
                TaskId::from_str("T-F")?,
            ],
        })
    );
    Ok(())
}

/// Scenario `@PLAN-03`: `TaskGraph::filter` extracts deterministic `All`, `Runnable`, and `PendingOnly` subgraphs.
#[test]
fn plan_03_task_graph_filter_extracts_all_runnable_and_pending_only() -> TestResult {
    let yaml = PlanYaml::try_new(
        "\
tasks:
- id: T-DONE
  title: Done root
  status: completed
- id: T-ACT
  title: Active work
  status: active
  depends_on:
  - T-DONE
- id: T-PEND-READY
  title: Pending ready
  status: pending
  depends_on:
  - T-DONE
- id: T-PEND-AFTER-ACT
  title: Pending after active
  status: pending
  depends_on:
  - T-ACT
- id: T-ERR
  title: Failed work
  status: error
  depends_on:
  - T-DONE
- id: T-PEND-AFTER-ERR
  title: Blocked by error
  status: pending
  depends_on:
  - T-ERR
"
        .to_owned(),
    )?;
    let graph = parse_plan_yaml(&yaml)?;

    let all = graph.filter(PlanFilter::All);
    assert_eq!(all.len(), 6);

    let runnable = graph.filter(PlanFilter::Runnable);
    let run_ids: Vec<&str> = runnable.tasks().iter().map(|t| t.id().as_str()).collect();
    assert_eq!(run_ids, vec!["T-ACT", "T-PEND-AFTER-ACT", "T-PEND-READY"]);
    assert_eq!(runnable.get(&TaskId::from_str("T-ACT")?).map(PlanTask::depends_on), Some(&[][..]));

    let pending = graph.filter(PlanFilter::PendingOnly);
    let pend_ids: Vec<&str> = pending.tasks().iter().map(|t| t.id().as_str()).collect();
    assert_eq!(pend_ids, vec!["T-PEND-READY"]);
    Ok(())
}

fn assert_unicode_separators_and_null_tokens() -> TestResult {
    for sep in ['\u{0085}', '\u{2028}', '\u{2029}'] {
        assert!(matches!(
            parse_plan_yaml(&PlanYaml::try_new(format!(
                "tasks:\n- id: A\n  title: Build\n  status: error\n- id: B\n  title: Publish\n  status: pending # blocked{sep}  depends_on: [A]\n"
            ))?),
            Err(PlanParseError::YamlSyntax { line: 7, .. })
        ));
    }
    let null_meta = parse_plan_yaml(&PlanYaml::try_new(
        "tasks:\n- id: A\n  title: Build\n  status: pending\n  git_branch: null\n  git_worktree_path: ~\n  assignee: NULL\n"
            .to_owned(),
    )?)?;
    let task_a = null_meta.get(&TaskId::from_str("A")?).ok_or("missing A")?;
    assert_eq!(
        (task_a.git_branch(), task_a.git_worktree_path(), task_a.assignee()),
        (None, None, None)
    );
    let quoted_meta = parse_plan_yaml(&PlanYaml::try_new(
        "tasks:\n- id: A\n  title: Build\n  status: pending\n  git_branch: \"null\"\n".to_owned(),
    )?)?;
    assert_eq!(
        quoted_meta
            .get(&TaskId::from_str("A")?)
            .and_then(|t| t.git_branch())
            .map(TaskBranch::as_str),
        Some("null")
    );
    Ok(())
}

/// Scenario `@PLAN-04`: `parse_plan_yaml` parses valid `dag-chart` YAML and fails closed on invalid input.
#[test]
fn plan_04_parse_plan_yaml_handles_dag_chart_syntax_and_rejects_invalid() -> TestResult {
    let valid = PlanYaml::try_new(
        "\
---
tasks:
- id: T-ROOT
  title: 'Root with ''single quotes'''
  description: |
    Multi-line
    description
  status: completed
  git_branch: dkubb/add/root
  git_worktree_path: worktrees/root
  assignee: worker-root
- id: T-CHILD
  title: \"Double-quoted child\"
  description: >-
    Folded
    text
  status: pending
  depends_on: [T-ROOT]
  git_prerequisites:
  - id: T-ROOT
    revision: 1234567890abcdef1234567890abcdef12345678
    first_consumer: 1234567890abcdef1234567890abcdef12345678
- id: T-FAILED
  title: Failed sibling task
  status: error
  error: \"failed gate\"
  evidence: 'gate exited with 1'
  qualification_evidence: 'verified on local checkout'
  gh_pull_request: dkubb/symbiote#132
  git_base_revision: 1111111111111111111111111111111111111111
  git_head_revision: 2222222222222222222222222222222222222222
...
"
        .to_owned(),
    )?;
    let graph = parse_plan_yaml(&valid)?;
    assert_eq!(graph.len(), 3);
    assert_eq!(
        graph.get(&TaskId::from_str("T-FAILED")?).map(PlanTask::status),
        Some(TaskStatus::Error)
    );
    assert_eq!(
        graph.get(&TaskId::from_str("T-ROOT")?).map(|t| t.title().as_str()),
        Some("Root with 'single quotes'")
    );
    assert_eq!(
        graph
            .get(&TaskId::from_str("T-CHILD")?)
            .and_then(|t| t.description().map(TaskDescription::as_str)),
        Some("Folded text")
    );

    let err_cases = [
        ("# empty", "missing"),
        ("tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  depend_on: []\n", "unknown"),
        ("tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  status: active\n", "dup_field"),
        ("tasks: []\ntasks: []\n", "dup_top"),
        ("tasks:\ntasks: []\n", "dup_top"),
        ("tasks:\n- id: T-1\n  title: 'unterminated\n  status: pending\n", "syntax"),
        (
            "tasks:\n- id: T-A\n  title: Task A\n  description: |\n      Six-space content\n    depends_on: [MISSING]\n  status: pending\n",
            "syntax6",
        ),
        (
            "tasks:\n- id: T-A\n  title: Build\n  status: error\n- id: T-B\n  title: Publish\n  status: pending\n  git_prerequisites:\n    depends_on: [T-A]\n",
            "syntax9",
        ),
    ];
    for (raw, kind) in err_cases {
        let err = parse_plan_yaml(&PlanYaml::try_new(raw.to_owned())?);
        match kind {
            "missing" => assert!(matches!(err, Err(PlanParseError::MissingTasksSection))),
            "unknown" => assert!(matches!(err, Err(PlanParseError::UnknownTaskField { .. }))),
            "dup_field" => assert!(matches!(err, Err(PlanParseError::DuplicateField { .. }))),
            "dup_top" => assert!(
                matches!(err, Err(PlanParseError::DuplicateTopLevelKey { line: 2, ref key }) if key == "tasks")
            ),
            "syntax" => assert!(matches!(err, Err(PlanParseError::YamlSyntax { .. }))),
            "syntax6" => assert!(matches!(err, Err(PlanParseError::YamlSyntax { line: 6, .. }))),
            _ => assert!(matches!(err, Err(PlanParseError::YamlSyntax { line: 9, .. }))),
        }
    }
    assert_decision_blocks()?;
    assert_bom_handling()?;
    assert_unicode_separators_and_null_tokens()?;
    assert_wave2_yaml_boundary_cases()?;
    assert_dag_chart_field_classification()?;
    Ok(())
}

fn assert_dag_chart_field_classification() -> TestResult {
    let valid_audit = parse_plan_yaml(&PlanYaml::try_new(
        "\
tasks:
- id: T-AUDIT
  title: Audit metadata task
  status: completed
  qualification_evidence: |
    Qualified with full suite
  gh_pull_request: dkubb/symbiote#42 # trailing comment
- id: T-NULL
  title: Null audit metadata task
  status: pending
  qualification_evidence: null
  gh_pull_request: ~
"
        .to_owned(),
    )?)?;
    assert_eq!(valid_audit.len(), 2);

    for bad_pr in ["owner/repo#0", "owner/repo", "./repo#1", "owner/..#1", "\"owner/repo#1 \""] {
        let doc = format!(
            "tasks:\n- id: T-1\n  title: Bad PR\n  status: pending\n  gh_pull_request: {bad_pr}\n"
        );
        assert!(matches!(
            parse_plan_yaml(&PlanYaml::try_new(doc)?),
            Err(PlanParseError::InvalidFieldValue { line: 5, field: "gh_pull_request", .. })
        ));
    }

    for (field, snippet) in [
        ("baseline_gates", "  baseline_gates: [T-0]\n"),
        (
            "functional_checkpoint",
            "  functional_checkpoint:\n    validation:\n      evidence: ok\n",
        ),
        (
            "edge_decision",
            "  edge_decision:\n    from: T-0\n    to: T-1\n    outcome: edge\n    evidence: ok\n",
        ),
        ("provisional_prerequisite", "  provisional_prerequisite: draft\n"),
    ] {
        let doc = format!("tasks:\n- id: T-1\n  title: Task\n  status: pending\n{snippet}");
        let err = parse_plan_yaml(&PlanYaml::try_new(doc)?);
        assert!(
            matches!(
                err,
                Err(PlanParseError::UnsupportedTaskField { line: 5, field: actual })
                    if actual == field
            ),
            "expected UnsupportedTaskField for {field}, got {err:?}"
        );
    }

    for key in [
        "baseline",
        "baseline_links",
        "conditional_scenarios",
        "evidence_policy",
        "instructions",
        "open_dependency_questions",
        "presentation_links",
        "pull_requests",
        "resolved_dependency_questions",
        "scope",
        "status",
        "status_vocabulary",
        "title",
        "working_rules",
    ] {
        let before = format!("{key}: value\ntasks: []\n");
        let after = format!("tasks: []\n{key}: value\n");
        assert!(matches!(
            parse_plan_yaml(&PlanYaml::try_new(before)?),
            Err(PlanParseError::UnsupportedTopLevelKey { line: 1, key: actual }) if actual == key
        ));
        assert!(matches!(
            parse_plan_yaml(&PlanYaml::try_new(after)?),
            Err(PlanParseError::UnsupportedTopLevelKey { line: 2, key: actual }) if actual == key
        ));
    }

    assert!(matches!(
        parse_plan_yaml(&PlanYaml::try_new("task: []\n".to_owned())?),
        Err(PlanParseError::UnknownTopLevelKey { line: 1, ref key }) if key == "task"
    ));
    assert!(matches!(
        parse_plan_yaml(&PlanYaml::try_new(
            "tasks:\n- id: T-1\n  title: Ok\n  status: pending\n  gh_pull_requests: a/b#1\n"
                .to_owned()
        )?),
        Err(PlanParseError::UnknownTaskField { line: 5, ref field }) if field == "gh_pull_requests"
    ));
    Ok(())
}

fn assert_wave2_yaml_boundary_cases() -> TestResult {
    let raw = "\
tasks:
- id: T-BASE
  title:
    \"Next-line quoted title\"
  description: |2
      leading line
      second indented
    flush line
  status: completed
  git_branch: \"feat: a # b\"
  git_base_revision: 1111111111111111111111111111111111111111
  git_head_revision: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
- id: T-NEXT
  title: Folded and escaped controls
  description: >-
    first para

    second para
  status: pending
  depends_on:
    [T-BASE]
- id: T-ESC
  title: Escaped control description
  description: \"x\\u0000\\u0085\\u2028\\u2029y\"
  status: pending
";
    let from_str_graph = TaskGraph::from_str(raw)?;
    let from_yaml_graph = TaskGraph::from_yaml(&PlanYaml::try_new(raw.to_owned())?)?;
    let parsed_graph = parse_plan_yaml(&PlanYaml::try_new(raw.to_owned())?)?;
    assert_eq!(from_str_graph, from_yaml_graph);
    assert_eq!(from_str_graph, parsed_graph);

    let base = from_str_graph.get(&TaskId::from_str("T-BASE")?).ok_or("missing T-BASE")?;
    assert_eq!(base.title().as_str(), "Next-line quoted title");
    assert_eq!(
        base.description().map(TaskDescription::as_str),
        Some("leading line\n  second indented\nflush line")
    );
    assert_eq!(base.git_branch().map(TaskBranch::as_str), Some("feat: a # b"));

    let next = from_str_graph.get(&TaskId::from_str("T-NEXT")?).ok_or("missing T-NEXT")?;
    assert_eq!(next.description().map(TaskDescription::as_str), Some("first para\nsecond para"));
    assert_eq!(next.depends_on(), &[TaskId::from_str("T-BASE")?]);

    let esc = from_str_graph.get(&TaskId::from_str("T-ESC")?).ok_or("missing T-ESC")?;
    assert_eq!(
        esc.description().map(TaskDescription::as_str),
        Some("x\0\u{0085}\u{2028}\u{2029}y")
    );
    assert_eof_block_scalars()
}

fn assert_eof_block_scalars() -> TestResult {
    for header in ["|", "|+", ">", ">+"] {
        let eof_desc = format!(
            "tasks:\n- id: T-1\n  title: Gate\n  status: pending\n  description: {header}\n    EOF body"
        );
        let graph = parse_plan_yaml(&PlanYaml::try_new(eof_desc)?)?;
        let task = graph.get(&TaskId::from_str("T-1")?).ok_or("missing T-1")?;
        assert_eq!(task.description().map(TaskDescription::as_str), Some("EOF body"));

        let eof_status =
            format!("tasks:\n- id: T-1\n  title: Gate\n  status: {header}\n    pending");
        let status_graph = parse_plan_yaml(&PlanYaml::try_new(eof_status)?)?;
        let status_task = status_graph.get(&TaskId::from_str("T-1")?).ok_or("missing T-1")?;
        assert_eq!(status_task.status(), TaskStatus::Pending);
    }

    for field in ["title", "git_branch", "assignee", "git_worktree_path"] {
        let expected_line = if field == "title" { 3 } else { 4 };
        for esc in [
            "\\0", "\\a", "\\b", "\\t", "\\\t", "\\n", "\\v", "\\f", "\\r", "\\e", "\\x01",
            "\\x09", "\\x0A", "\\x0C", "\\x0D", "\\x7F", "\\x80", "\\N", "\\L", "\\P", "\\u202E",
        ] {
            for sample in [format!("{esc}Gate"), format!("a{esc}b"), format!("Gate{esc}")] {
                let doc = if field == "title" {
                    format!("tasks:\n- id: T-1\n  title: \"{sample}\"\n  status: pending\n")
                } else {
                    format!(
                        "tasks:\n- id: T-1\n  title: Safe\n  {field}: \"{sample}\"\n  status: pending\n"
                    )
                };
                assert!(
                    matches!(
                        parse_plan_yaml(&PlanYaml::try_new(doc)?),
                        Err(PlanParseError::InvalidFieldValue { line, field: actual, .. })
                            if line == expected_line && actual == field
                    ),
                    "expected InvalidFieldValue on `{field}` line {expected_line} for `{sample}`"
                );
            }
        }
        for padded in ["  Gate  ", "\\ Gate\\ "] {
            let padded_doc = if field == "title" {
                format!("tasks:\n- id: T-1\n  title: \"{padded}\"\n  status: pending\n")
            } else {
                format!(
                    "tasks:\n- id: T-1\n  title: Safe\n  {field}: \"{padded}\"\n  status: pending\n"
                )
            };
            let padded_graph = parse_plan_yaml(&PlanYaml::try_new(padded_doc)?)?;
            let padded_task = padded_graph.get(&TaskId::from_str("T-1")?).ok_or("missing T-1")?;
            let actual = match field {
                "title" => Some(padded_task.title().as_str()),
                "git_branch" => padded_task.git_branch().map(TaskBranch::as_str),
                "assignee" => padded_task.assignee().map(TaskAssignee::as_str),
                _ => padded_task.git_worktree_path().map(TaskWorktreePath::as_str),
            };
            assert_eq!(actual, Some("Gate"));
        }

        for header in ["|", "|+", ">", ">+"] {
            let eof_doc = if field == "title" {
                format!("tasks:\n- id: T-1\n  status: pending\n  title: {header}\n    Gate")
            } else {
                format!(
                    "tasks:\n- id: T-1\n  title: Safe\n  status: pending\n  {field}: {header}\n    Gate"
                )
            };
            let graph = parse_plan_yaml(&PlanYaml::try_new(eof_doc)?)?;
            let task = graph.get(&TaskId::from_str("T-1")?).ok_or("missing T-1")?;
            let eof_actual = match field {
                "title" => Some(task.title().as_str()),
                "git_branch" => task.git_branch().map(TaskBranch::as_str),
                "assignee" => task.assignee().map(TaskAssignee::as_str),
                _ => task.git_worktree_path().map(TaskWorktreePath::as_str),
            };
            assert_eq!(eof_actual, Some("Gate"));
        }
    }

    // Full YAML 1.2 double-quoted escape set in description and audit fields,
    // plus syntax refusal for `\q` and malformed `\x`.
    let yaml_1_2_escapes = parse_plan_yaml(&PlanYaml::try_new(
        "tasks:\n- id: T-YAML12\n  title: \"ok\\ \\\"\\/\\\\\\_\\x41\"\n  description: \"<\\0\\a\\b\\t\\\t\\n\\v\\f\\r\\e\\ \\\"\\/\\\\\\N\\_\\L\\P\\x01\\x7F\\x80\\u00E9\\U0001F680>\"\n  status: completed\n  error: \"\\e[31merr\\e[0m\\x07\"\n  evidence: \"\\e[32mok\\e[0m\\N\\L\\P\"\n"
            .to_owned(),
    )?)?;
    let y12 = yaml_1_2_escapes.get(&TaskId::from_str("T-YAML12")?).ok_or("missing T-YAML12")?;
    assert_eq!(y12.title().as_str(), "ok \"/\\\u{00A0}A");
    assert_eq!(
        y12.description().map(TaskDescription::as_str),
        Some(
            "<\0\x07\x08\t\t\n\x0B\x0C\r\x1B \"/\\\u{0085}\u{00A0}\u{2028}\u{2029}\x01\x7F\u{0080}\u{00E9}\u{1F680}>"
        )
    );
    for bad in ["\"\\q\"", "\"\\x\"", "\"\\x1\"", "\"\\x1G\""] {
        let doc =
            format!("tasks:\n- id: T-1\n  title: Bad\n  description: {bad}\n  status: pending\n");
        assert!(matches!(
            parse_plan_yaml(&PlanYaml::try_new(doc)?),
            Err(PlanParseError::YamlSyntax { line: 4, .. })
        ));
    }
    Ok(())
}

fn assert_decision_blocks() -> TestResult {
    let valid_decision = PlanYaml::try_new(
        "\
tasks:
- id: T-DECISION
  title: Recorded decision task
  status: completed
  decision:
    answer: Keep strict schema validation
    decision_maker: Dan Kubb
    evidence: Recorded during Wave-1 triage
"
        .to_owned(),
    )?;
    let graph = parse_plan_yaml(&valid_decision)?;
    assert_eq!(graph.len(), 1);
    assert_eq!(
        graph.get(&TaskId::from_str("T-DECISION")?).map(PlanTask::status),
        Some(TaskStatus::Completed)
    );
    assert!(matches!(
        parse_plan_yaml(&PlanYaml::try_new(
            "tasks:\n- id: T-Q\n  title: Question\n  status: completed\n  decision:\n    answer: Keep\n    decision_maker: Dan\n"
                .to_owned()
        )?),
        Err(PlanParseError::InvalidFieldValue { line: 5, field: "decision", .. })
    ));
    assert!(matches!(
        parse_plan_yaml(&PlanYaml::try_new(
            "tasks:\n- id: T-Q\n  title: Question\n  status: completed\n  decision:\n    answer: Keep\n    decision_maker: Dan\n    evidence: Recorded\n    extra_key: nope\n"
                .to_owned()
        )?),
        Err(PlanParseError::InvalidFieldValue { line: 9, field: "decision", .. })
    ));
    Ok(())
}

fn assert_bom_handling() -> TestResult {
    let bom_graph = parse_plan_yaml(&PlanYaml::try_new(
        "\u{feff}---\ntasks:\n- id: T-BOM\n  title: BOM task\n  status: pending\n".to_owned(),
    )?)?;
    assert_eq!(bom_graph.len(), 1);
    assert_eq!(bom_graph.tasks()[0].id().as_str(), "T-BOM");
    assert!(
        parse_plan_yaml(&PlanYaml::try_new("\u{feff}\u{feff}tasks: []\n".to_owned())?).is_err()
    );

    // Trailing comma in inline depends_on sequence is valid YAML 1.2; empty leading/middle elements fail.
    let trailing_graph = parse_plan_yaml(&PlanYaml::try_new(
        "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Beta\n  status: pending\n  depends_on: [T-A,]\n"
            .to_owned(),
    )?)?;
    assert_eq!(
        trailing_graph.get(&TaskId::from_str("T-B")?).map(symbiote_plan::PlanTask::depends_on),
        Some(&[TaskId::from_str("T-A")?][..])
    );
    assert!(matches!(
        parse_plan_yaml(&PlanYaml::try_new(
            "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n  depends_on: [,]\n".to_owned()
        )?),
        Err(PlanParseError::YamlSyntax { line: 5, .. })
    ));

    // Multi-line inline depends_on sequences parse cleanly while unclosed sequences fail closed.
    let multiline_graph = parse_plan_yaml(&PlanYaml::try_new(
        "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Beta\n  status: pending\n  depends_on: [T-A\n    ]\n- id: T-C\n  title: Gamma\n  status: pending\n  depends_on: [\n    T-A, # first\n    T-B,\n    ]\n"
            .to_owned(),
    )?)?;
    assert_eq!(
        multiline_graph.get(&TaskId::from_str("T-B")?).map(symbiote_plan::PlanTask::depends_on),
        Some(&[TaskId::from_str("T-A")?][..])
    );
    assert_eq!(
        multiline_graph.get(&TaskId::from_str("T-C")?).map(symbiote_plan::PlanTask::depends_on),
        Some(&[TaskId::from_str("T-A")?, TaskId::from_str("T-B")?][..])
    );
    assert!(matches!(
        parse_plan_yaml(&PlanYaml::try_new(
            "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n  depends_on: [T-A\n  assignee: bob\n"
                .to_owned()
        )?),
        Err(PlanParseError::YamlSyntax { line: 5, .. })
    ));
    Ok(())
}

/// Scenario `@PLAN-05`: Single-root single-leaf diamond `TaskGraph` compiles with zero synthetic transitions.
#[test]
fn plan_05_diamond_compiles_without_synthetic_steps_preserving_port_order() -> TestResult {
    let yaml = PlanYaml::try_new(
        "\
tasks:
- id: T-D
  title: Join
  status: pending
  depends_on:
  - T-C
  - T-B
- id: T-B
  title: Left
  status: pending
  depends_on: [T-A]
- id: T-C
  title: Right
  status: pending
  depends_on: [T-A]
- id: T-A
  title: Start
  status: pending
"
        .to_owned(),
    )?;
    let graph = parse_plan_yaml(&yaml)?;
    let compiled = graph.compile(PlanFilter::All)?;

    assert!(!compiled.has_plan_fork());
    assert!(!compiled.has_plan_join());
    assert_eq!(compiled.workflow().net().places().len(), 6);
    assert_eq!(compiled.workflow().net().transitions().len(), 4);

    let td = compiled.binding_for_task(&TaskId::from_str("T-D")?).ok_or("missing T-D")?;
    assert_eq!(td.depends_on(), &[TaskId::from_str("T-C")?, TaskId::from_str("T-B")?]);

    let td_tr = compiled.workflow().net().transition(td.transition_id()).ok_or("missing tr")?;
    assert!(td_tr.inputs().iter().all(|p| p.kind() == PortKind::Dependency));
    fire_topologically(&compiled)?;
    Ok(())
}

/// Scenario `@PLAN-06`: Multi-root multi-leaf `TaskGraph` inserts `PlanFork` and `PlanJoin` with deterministic bindings.
#[test]
fn plan_06_multi_root_multi_leaf_inserts_fork_and_join_with_bijection() -> TestResult {
    let yaml = PlanYaml::try_new(
        "\
tasks:
- id: T-ROOT-2
  title: Second root
  status: pending
- id: T-ROOT-1
  title: First root
  status: pending
- id: T-LEAF-1
  title: Leaf one
  status: pending
  depends_on: [T-ROOT-1]
- id: T-LEAF-2
  title: Leaf two
  status: pending
  depends_on: [T-ROOT-1, T-ROOT-2]
"
        .to_owned(),
    )?;
    let compiled = parse_plan_yaml(&yaml)?.compile(PlanFilter::All)?;
    assert_eq!(CAP_PLAN_FORK.as_u16(), 1);
    assert_eq!(CAP_PLAN_JOIN.as_u16(), 2);
    assert_eq!(compiled.filter(), PlanFilter::All);
    assert!(compiled.has_plan_fork());
    assert!(compiled.has_plan_join());

    let fork = compiled.binding(CAP_PLAN_FORK).ok_or("missing CAP_PLAN_FORK")?;
    assert_eq!(fork.kind(), PlanStepKind::PlanFork);
    assert!(fork.kind().is_synthetic());
    assert!(matches!(fork.body(), TaskBindingBody::PlanFork));

    let join = compiled.binding(CAP_PLAN_JOIN).ok_or("missing CAP_PLAN_JOIN")?;
    assert_eq!(join.kind(), PlanStepKind::PlanJoin);
    assert!(join.kind().is_synthetic());
    let expected_leaves =
        JoinedLeaves::try_new(vec![TaskId::from_str("T-LEAF-1")?, TaskId::from_str("T-LEAF-2")?])?;
    assert!(matches!(
        join.body(),
        TaskBindingBody::PlanJoin(leaves) if leaves.as_slice() == expected_leaves.as_slice()
    ));

    let mut wf_caps = BTreeSet::new();
    for tr in compiled.workflow().net().transitions() {
        if let TransitionBody::Atomic(cap) = tr.body() {
            assert!(wf_caps.insert(*cap));
            let binding = compiled.binding(*cap).ok_or("missing binding")?;
            assert_eq!(binding.transition_id(), tr.id());
            assert_eq!(compiled.binding_for_transition(tr.id()), Some(binding));
            if let TaskBindingBody::Task(bound) = binding.body() {
                assert_eq!(binding.task(), Some(bound));
                assert_eq!(bound.capability_id(), *cap);
                assert_eq!(bound.attempt(), None);
            }
        }
    }
    let meta_task = PlanTask::new(
        TaskId::from_str("T-META")?,
        TaskTitle::from_str("Meta")?,
        TaskStatus::Pending,
    )
    .with_description(TaskDescription::from_str("Desc")?)
    .with_git_branch(TaskBranch::from_str("main")?)
    .with_git_worktree_path(TaskWorktreePath::from_str("wt/meta")?)
    .with_assignee(TaskAssignee::from_str("worker")?);
    assert_eq!(meta_task.description().map(TaskDescription::as_str), Some("Desc"));
    assert_eq!(meta_task.git_branch().map(TaskBranch::as_str), Some("main"));
    assert_eq!(meta_task.git_worktree_path().map(TaskWorktreePath::as_str), Some("wt/meta"));
    assert_eq!(meta_task.assignee().map(TaskAssignee::as_str), Some("worker"));
    let catalog_caps: BTreeSet<_> = compiled.bindings().keys().copied().collect();
    assert_eq!(wf_caps, catalog_caps);
    assert_eq!(
        compiled
            .binding_for_task(&TaskId::from_str("T-ROOT-1")?)
            .map(|b| b.capability_id().as_u16()),
        Some(FIRST_TASK_CAPABILITY_ID)
    );
    fire_topologically(&compiled)?;
    Ok(())
}

const fn compile_error_variant_code(err: &CompileError) -> u8 {
    match err {
        CompileError::EmptySubgraph { .. } => 1,
        CompileError::PlaceLimitExceeded { .. } => 2,
        CompileError::TransitionLimitExceeded { .. } => 3,
        CompileError::InputPortLimitExceeded { .. } => 4,
        CompileError::OutputPortLimitExceeded { .. } => 5,
        CompileError::Transition(_) => 6,
        CompileError::PetriNet(_) => 7,
        CompileError::WorkflowNet(_) => 8,
    }
}

/// Scenario `@PLAN-07`: Compilation rejects empty subgraphs and Petri capacity overflows fail-closed.
#[test]
fn plan_07_compilation_rejects_empty_and_oversized_subgraphs() -> TestResult {
    assert_eq!(MAX_PLAN_TASKS, 1_024);
    assert_eq!(PETRI_MAX_TRANSITIONS, 1_024);
    assert_eq!(PLAN_TRANSITION_LIFECYCLE_TICKS, 4);
    assert_eq!(PLAN_COMPLETION_TICKS, 1);
    assert_eq!(MAX_COMPILED_PLAN_TICKS, 4_097);

    let completed = parse_plan_yaml(&PlanYaml::try_new(
        "tasks:\n- id: T-DONE\n  title: Done\n  status: completed\n".to_owned(),
    )?)?;
    let Err(empty_err) = completed.compile(PlanFilter::Runnable) else {
        return Err("completed graph must yield EmptySubgraph".into());
    };
    assert_eq!(empty_err, CompileError::EmptySubgraph { filter: PlanFilter::Runnable });
    assert_eq!(compile_error_variant_code(&empty_err), 1);

    // (MAX_TRANSITIONS - 1) tasks across two roots and two leaves add synthetic
    // PlanFork + PlanJoin -> MAX_TRANSITIONS + 1 transitions.
    let half = MAX_TRANSITIONS / 2;
    let mut split_tasks = vec![
        PlanTask::new(TaskId::from_str("A-000")?, TaskTitle::from_str("A0")?, TaskStatus::Pending),
        PlanTask::new(TaskId::from_str("B-000")?, TaskTitle::from_str("B0")?, TaskStatus::Pending),
    ];
    for i in 1..half {
        let prev = TaskId::from_str(&format!("A-{:03}", i - 1))?;
        split_tasks.push(
            PlanTask::new(
                TaskId::from_str(&format!("A-{i:03}"))?,
                TaskTitle::from_str(&format!("A {i}"))?,
                TaskStatus::Pending,
            )
            .with_depends_on(vec![prev]),
        );
    }
    for i in 1..(MAX_TRANSITIONS - 1 - half) {
        let prev = TaskId::from_str(&format!("B-{:03}", i - 1))?;
        split_tasks.push(
            PlanTask::new(
                TaskId::from_str(&format!("B-{i:03}"))?,
                TaskTitle::from_str(&format!("B {i}"))?,
                TaskStatus::Pending,
            )
            .with_depends_on(vec![prev]),
        );
    }
    assert_eq!(
        TaskGraph::try_new(split_tasks)?.compile(PlanFilter::All),
        Err(CompileError::TransitionLimitExceeded {
            required: MAX_TRANSITIONS + 1,
            max: MAX_TRANSITIONS,
        })
    );

    let mut fanout = vec![PlanTask::new(
        TaskId::from_str("A-ROOT")?,
        TaskTitle::from_str("Root")?,
        TaskStatus::Pending,
    )];
    for i in 0..=MAX_OUTPUT_PLACES {
        fanout.push(
            PlanTask::new(
                TaskId::from_str(&format!("L-{i:03}"))?,
                TaskTitle::from_str(&format!("Leaf {i}"))?,
                TaskStatus::Pending,
            )
            .with_depends_on(vec![TaskId::from_str("A-ROOT")?]),
        );
    }
    assert_eq!(
        TaskGraph::try_new(fanout)?.compile(PlanFilter::All),
        Err(CompileError::OutputPortLimitExceeded {
            task_id: Some(TaskId::from_str("A-ROOT")?),
            count: MAX_OUTPUT_PLACES + 1,
            max: MAX_OUTPUT_PLACES,
        })
    );

    let mut chain_places = vec![PlanTask::new(
        TaskId::from_str("P-000")?,
        TaskTitle::from_str("Node 0")?,
        TaskStatus::Pending,
    )];
    for i in 1..MAX_PLACES {
        let prev = TaskId::from_str(&format!("P-{:03}", i - 1))?;
        chain_places.push(
            PlanTask::new(
                TaskId::from_str(&format!("P-{i:03}"))?,
                TaskTitle::from_str(&format!("Node {i}"))?,
                TaskStatus::Pending,
            )
            .with_depends_on(vec![prev]),
        );
    }
    assert_eq!(
        TaskGraph::try_new(chain_places)?.compile(PlanFilter::All),
        Err(CompileError::PlaceLimitExceeded { required: MAX_PLACES + 1, max: MAX_PLACES })
    );
    Ok(())
}

fn check_absent_marker(path: &std::path::Path, err: &std::io::Error) -> Result<(), String> {
    if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
        Ok(())
    } else {
        Err(format!("cannot inspect checkout marker `{}`: {err}", path.display()))
    }
}

fn has_checkout_root_markers(dir: &std::path::Path) -> Result<bool, String> {
    let git_path = dir.join(".git");
    match fs::symlink_metadata(&git_path) {
        Ok(_) => return Ok(true),
        Err(err) => check_absent_marker(&git_path, &err)?,
    }
    let manifest_path = dir.join("xtask/Cargo.toml");
    match fs::metadata(&manifest_path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(err) => {
            check_absent_marker(&manifest_path, &err)?;
            Ok(false)
        }
    }
}

fn any_ancestor_has_checkout_root_markers<'a>(
    ancestors: impl Iterator<Item = &'a std::path::Path>,
) -> Result<bool, String> {
    for ancestor in ancestors {
        if has_checkout_root_markers(ancestor)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verify_manifest_dir_in(
    compiled_dir: &std::path::Path,
    runtime_dir: Option<&std::path::Path>,
    current_dir: Option<&std::path::Path>,
) -> Result<PathBuf, String> {
    let compiled = fs::canonicalize(compiled_dir).map_err(|err| {
        format!(
            "cannot canonicalize compiled manifest directory `{}`: {err}",
            compiled_dir.display()
        )
    })?;
    let compiled_root = compiled.parent().and_then(std::path::Path::parent).ok_or_else(|| {
        format!("compiled manifest directory `{}` has no repository root", compiled.display())
    })?;
    if let Some(runtime_raw) = runtime_dir {
        let runtime = fs::canonicalize(runtime_raw).map_err(|err| {
            format!(
                "cannot canonicalize runtime CARGO_MANIFEST_DIR `{}`: {err}",
                runtime_raw.display()
            )
        })?;
        if runtime != compiled {
            return Err(format!(
                "test binary was built for manifest `{}`, not `{}`. Use a separate CARGO_TARGET_DIR per checkout or force a rebuild with `cargo clean -p symbiote-plan`.",
                compiled.display(),
                runtime.display(),
            ));
        }
    }
    let current_dir = current_dir.ok_or_else(|| {
        "current directory is unavailable. Change into the target checkout before running tests."
            .to_owned()
    })?;
    let canonical_dir = fs::canonicalize(current_dir).map_err(|err| {
        format!("cannot canonicalize current directory `{}`: {err}", current_dir.display())
    })?;
    if canonical_dir != compiled_root {
        if has_checkout_root_markers(&canonical_dir)? {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is another checkout root. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote-plan`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
        let marked_compiled_root =
            if has_checkout_root_markers(compiled_root)? { Some(compiled_root) } else { None };
        let inside_other_checkout = any_ancestor_has_checkout_root_markers(
            canonical_dir
                .ancestors()
                .take_while(|ancestor| marked_compiled_root != Some(*ancestor))
                .skip(1),
        )?;
        if inside_other_checkout {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is inside another checkout rather than at its root. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote-plan`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
        let inside_compiled =
            marked_compiled_root.is_some_and(|root| canonical_dir.starts_with(root));
        if runtime_dir.is_none() && !inside_compiled {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and CARGO_MANIFEST_DIR is unset while current directory `{}` is outside any checkout. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote-plan`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
    }
    Ok(compiled)
}

fn verified_manifest_dir() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    verify_manifest_dir_in(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        runtime.as_deref(),
        cwd.as_deref(),
    )
}

#[test]
fn plan_manifest_dir_guard_refuses_mismatched_runtime_and_other_or_nested_checkout()
-> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    let temp_base = fs::canonicalize(std::env::temp_dir()).map_err(|err| err.to_string())?;
    let root = temp_base.join(format!(
        "symbiote-plan-manifest-guard-{}-{}",
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).map_err(|err| err.to_string())?;
    let _guard = TempGuard(root.clone());

    let fixture_root = root.join("target");
    let compiled_root = fixture_root.join("checkout-a");
    let compiled_manifest = compiled_root.join("crates/symbiote-plan");
    let compiled_subdir = compiled_root.join("apps");
    let nested_root = compiled_root.join(".worktrees/b");
    let nested_subdir = nested_root.join("crates");
    let other_dir = fixture_root.join("checkout-b");
    let other_manifest = other_dir.join("crates/symbiote-plan");
    let other_subdir = other_dir.join("crates");
    for dir in
        [&compiled_manifest, &compiled_subdir, &nested_subdir, &other_manifest, &other_subdir]
    {
        fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    }
    for (file, body) in [
        (compiled_root.join(".git"), "gitdir: /tmp/fake-a\n"),
        (nested_root.join(".git"), "gitdir: ../../../.git/worktrees/b\n"),
        (other_dir.join(".git"), "gitdir: /tmp/fake-b\n"),
        (compiled_subdir.join("xtask"), "not a dir\n"),
    ] {
        fs::write(file, body).map_err(|err| err.to_string())?;
    }

    let canonical_manifest = fs::canonicalize(&compiled_manifest).map_err(|err| err.to_string())?;
    let fs_root = canonical_manifest.ancestors().last().ok_or("no filesystem root")?;
    for cwd in [&compiled_root, &compiled_subdir] {
        for rt in [Some(compiled_manifest.as_path()), None] {
            assert_eq!(
                verify_manifest_dir_in(&compiled_manifest, rt, Some(cwd)),
                Ok(canonical_manifest.clone())
            );
        }
    }
    if !has_checkout_root_markers(fs_root)? {
        assert_eq!(
            verify_manifest_dir_in(&compiled_manifest, Some(&compiled_manifest), Some(fs_root)),
            Ok(canonical_manifest.clone())
        );
        let err = verify_manifest_dir_in(&compiled_manifest, None, Some(fs_root))
            .err()
            .ok_or("expected unset outside checkout to refuse")?;
        assert!(
            err.contains("CARGO_MANIFEST_DIR is unset") && err.contains("outside any checkout")
        );
    }

    let mismatch = verify_manifest_dir_in(&compiled_manifest, Some(&other_manifest), None)
        .err()
        .ok_or("expected mismatched runtime manifest to refuse")?;
    assert!(
        mismatch.contains("CARGO_TARGET_DIR") && mismatch.contains("cargo clean -p symbiote-plan")
    );

    for (bad_cwd, expected) in [
        (&other_dir, "another checkout root"),
        (&nested_root, "another checkout root"),
        (&other_subdir, "inside another checkout rather than at its root"),
        (&nested_subdir, "inside another checkout rather than at its root"),
    ] {
        for rt in [Some(compiled_manifest.as_path()), None] {
            let err = verify_manifest_dir_in(&compiled_manifest, rt, Some(bad_cwd))
                .err()
                .ok_or("expected foreign or nested checkout to refuse")?;
            assert!(err.contains(expected), "unexpected error: {err}");
        }
    }
    let missing_dir = fixture_root.join("missing-cwd");
    for (rt, cwd) in [
        (Some(compiled_manifest.as_path()), None),
        (Some(compiled_manifest.as_path()), Some(missing_dir.as_path())),
        (None, None),
    ] {
        assert!(verify_manifest_dir_in(&compiled_manifest, rt, cwd).is_err());
    }

    #[cfg(unix)]
    {
        let broken_subdir = compiled_root.join("broken/sub");
        fs::create_dir_all(compiled_root.join("broken/xtask")).map_err(|err| err.to_string())?;
        fs::create_dir_all(&broken_subdir).map_err(|err| err.to_string())?;
        std::os::unix::fs::symlink("Cargo.toml", compiled_root.join("broken/xtask/Cargo.toml"))
            .map_err(|err| err.to_string())?;
        let marker_err = verify_manifest_dir_in(&compiled_manifest, None, Some(&broken_subdir))
            .err()
            .ok_or("expected marker I/O error to refuse fail-closed")?;
        assert!(marker_err.contains("cannot inspect checkout marker"));
    }

    Ok(())
}

/// Scenario `@PLAN-08`: Repository live `plan.yaml` parses, compiles, and fires from `entry` to `exit`.
#[test]
fn plan_08_live_repository_plan_yaml_parses_compiles_and_fires_end_to_end() -> TestResult {
    let manifest_dir = verified_manifest_dir()?;
    let plan_path = manifest_dir.join("../../plan.yaml");
    let raw_yaml = fs::read_to_string(&plan_path)?;
    let plan_yaml = PlanYaml::try_new(raw_yaml)?;

    let graph = parse_plan_yaml(&plan_yaml)?;
    assert!(!graph.is_empty());

    // Compile the full historical plan under PlanFilter::All and execute it end-to-end.
    let compiled_all = graph.compile(PlanFilter::All)?;
    assert_eq!(compiled_all.task_order().len(), graph.len());
    assert_eq!(compiled_all.workflow().net().transitions().len(), compiled_all.bindings().len());
    fire_topologically(&compiled_all)?;

    // Compile PlanFilter::Runnable when active or pending tasks exist in the live plan.
    if !graph.filter(PlanFilter::Runnable).is_empty() {
        let compiled_runnable = graph.compile(PlanFilter::Runnable)?;
        assert_eq!(
            compiled_runnable.workflow().net().transitions().len(),
            compiled_runnable.bindings().len()
        );
        for binding in compiled_runnable.bindings().values() {
            if binding.kind().is_task() {
                assert!(binding.task_id().is_some());
                assert!(binding.status().is_some_and(|st| st.is_pending() || st.is_active()));
            }
        }
        fire_topologically(&compiled_runnable)?;
    }

    Ok(())
}

/// Scenario `@PLAN-09`: `CompiledBudget` rejects missing `PlanTask` `Transition`s and structurally impossible count tuples.
#[test]
fn plan_09_compiled_budget_requires_at_least_one_task_transition() -> TestResult {
    for (places, transitions, fork, join) in
        [(2, 1, 0, 0), (3, 2, 0, 0), (6, 4, 1, 0), (6, 4, 0, 1), (6, 4, 1, 1)]
    {
        let budget = CompiledBudget::try_new(places, transitions, fork, join)?;
        assert_eq!(*budget.places(), places);
        assert_eq!(*budget.transitions(), transitions);
        assert_eq!(*budget.fork_transitions(), fork);
        assert_eq!(*budget.join_transitions(), join);
    }

    for (places, transitions, fork, join) in
        [(2, 1, 1, 0), (2, 1, 0, 1), (2, 1, 1, 1), (2, 2, 1, 1)]
    {
        assert_eq!(
            CompiledBudget::try_new(places, transitions, fork, join),
            Err(CompiledBudgetError::MissingTask)
        );
    }

    for (places, transitions, fork, join) in
        [(2, 2, 0, 0), (2, 2, 1, 0), (2, 2, 0, 1), (2, 3, 1, 1), (5, 4, 1, 1)]
    {
        assert_eq!(
            CompiledBudget::try_new(places, transitions, fork, join),
            Err(CompiledBudgetError::InconsistentCounts)
        );
    }

    // Exhaustive differential check over all simple DAGs with 1..=5 tasks:
    // TaskGraph::compiled_budget() must match TaskGraph::compile(PlanFilter::All) identically.
    for n in 1usize..=5 {
        let mut pairs = Vec::new();
        for u in 0..n {
            for v in (u + 1)..n {
                pairs.push((u, v));
            }
        }
        let mask_count = 1usize << pairs.len();
        for mask in 0..mask_count {
            let mut tasks = Vec::with_capacity(n);
            for v in 0..n {
                let mut deps = Vec::new();
                for (bit, &(u, dst)) in pairs.iter().enumerate() {
                    if dst == v && (mask & (1usize << bit)) != 0 {
                        deps.push(TaskId::try_new(format!("T-{u}"))?);
                    }
                }
                tasks.push(
                    PlanTask::new(
                        TaskId::try_new(format!("T-{v}"))?,
                        TaskTitle::try_new(format!("Task {v}"))?,
                        TaskStatus::Pending,
                    )
                    .with_depends_on(deps),
                );
            }
            let graph = TaskGraph::try_new(tasks)?;
            let budget =
                graph.compiled_budget().ok_or("small DAG must yield a valid CompiledBudget")?;
            let compiled = graph.compile(PlanFilter::All)?;
            assert_eq!(*budget.places(), compiled.workflow().net().places().len());
            assert_eq!(*budget.transitions(), compiled.workflow().net().transitions().len());
            assert_eq!(budget.has_fork(), compiled.has_plan_fork());
            assert_eq!(budget.has_join(), compiled.has_plan_join());
        }
    }

    Ok(())
}

/// Scenario `@PLAN-10`: Declared dependency edges stay `PortKind::Dependency` across splices while `classify_dependency_ports` identifies transitive redundancy.
#[test]
fn plan_10_transitive_dependency_edges_stay_dependency_ports_preserving_metadata() -> TestResult {
    let yaml = PlanYaml::try_new(
        "\
tasks:
- id: T-A
  title: Root A
  status: pending
- id: T-B
  title: Middle B
  status: pending
  depends_on: [T-A]
- id: T-C
  title: Middle C
  status: pending
  depends_on: [T-A]
- id: T-D
  title: Join D with transitive root shortcut
  status: pending
  depends_on: [T-A, T-B, T-C]
"
        .to_owned(),
    )?;
    let graph = parse_plan_yaml(&yaml)?;
    let compiled = graph.compile(PlanFilter::All)?;

    let td = compiled.binding_for_task(&TaskId::from_str("T-D")?).ok_or("missing T-D")?;
    assert_eq!(
        td.depends_on(),
        &[TaskId::from_str("T-A")?, TaskId::from_str("T-B")?, TaskId::from_str("T-C")?]
    );

    let td_tr = compiled.workflow().net().transition(td.transition_id()).ok_or("missing T-D tr")?;
    let td_kinds: Vec<PortKind> =
        td_tr.inputs().iter().map(symbiote_petri::InputPort::kind).collect();
    assert_eq!(td_kinds, vec![PortKind::Dependency, PortKind::Dependency, PortKind::Dependency]);

    let classified =
        symbiote_plan::classify_dependency_ports(4, &[(0, 1), (0, 2), (0, 3), (1, 3), (2, 3)]);
    assert_eq!(
        classified,
        Some(vec![
            PortKind::Dependency,
            PortKind::Dependency,
            PortKind::Control,
            PortKind::Dependency,
            PortKind::Dependency,
        ])
    );

    for task in graph.tasks() {
        let binding = compiled.binding_for_task(task.id()).ok_or("missing task binding")?;
        let tr = compiled
            .workflow()
            .net()
            .transition(binding.transition_id())
            .ok_or("missing task transition")?;
        assert!(tr.inputs().iter().all(|p| p.kind() == PortKind::Dependency));
    }

    fire_topologically(&compiled)?;
    Ok(())
}

/// Bound to `spec/features/plan.feature` (`@PLAN-11`).
#[test]
fn plan_11_task_binding_constrains_task_capabilities_to_1001_through_2024() -> TestResult {
    assert_eq!(FIRST_TASK_CAPABILITY_ID, 1001);
    assert_eq!(LAST_TASK_CAPABILITY_ID, 2024);
    assert_eq!(PLAN_FIRST_TASK_CAP, FIRST_TASK_CAPABILITY_ID);
    assert_eq!(PLAN_LAST_TASK_CAP, LAST_TASK_CAPABILITY_ID);

    assert_eq!(task_capability_raw(0), Some(1001));
    assert_eq!(task_capability_raw(1023), Some(2024));
    assert_eq!(task_capability_raw(1024), None);

    let task = PlanTask::new(
        TaskId::from_str("T-BOUND")?,
        TaskTitle::from_str("Capability boundary task")?,
        TaskStatus::Pending,
    );

    let below = CapabilityId::const_new::<1000>();
    let first = CapabilityId::const_new::<1001>();
    let last = CapabilityId::const_new::<2024>();
    let above = CapabilityId::const_new::<2025>();

    assert_eq!(
        BoundTask::try_from_plan_task(below, &task),
        Err(TaskBindingError::ReservedTaskCapability(below))
    );
    assert_eq!(
        BoundTask::try_from_plan_task(above, &task),
        Err(TaskBindingError::TaskCapabilityOutOfRange(above))
    );

    let bound_first = BoundTask::try_from_plan_task(first, &task)?;
    let bound_last = BoundTask::try_from_plan_task(last, &task)?;
    assert_eq!(bound_first.capability_id(), first);
    assert_eq!(bound_last.capability_id(), last);

    let binding_first = TaskBinding::for_task(TransitionId::const_new::<1>(), bound_first);
    let binding_last = TaskBinding::for_task(TransitionId::const_new::<2>(), bound_last);
    assert_eq!(binding_first.capability_id(), first);
    assert_eq!(binding_last.capability_id(), last);

    #[cfg(feature = "serde")]
    {
        let first_json = serde_json::to_string(&binding_first)?;
        let last_json = serde_json::to_string(&binding_last)?;
        assert_eq!(serde_json::from_str::<TaskBinding>(&first_json)?, binding_first);
        assert_eq!(serde_json::from_str::<TaskBinding>(&last_json)?, binding_last);

        let below_json = first_json.replace("\"capability_id\":1001", "\"capability_id\":1000");
        let above_json = last_json.replace("\"capability_id\":2024", "\"capability_id\":2025");
        assert!(serde_json::from_str::<TaskBinding>(&below_json).is_err());
        assert!(serde_json::from_str::<TaskBinding>(&above_json).is_err());
    }

    Ok(())
}

/// Bound to `spec/features/plan.feature` (`@PLAN-12`).
#[test]
fn plan_12_gate_loop_compiles_acyclic_bounded_work_gates_feedback_net() -> TestResult {
    use symbiote_petri::FireError;
    use symbiote_plan::{
        GATE_FAIL_GUARD, GATE_PASS_GUARD, GateRouteDecision, MaxTaskTries, TaskAttempt,
        TaskTryNumber, WORK_DONE_GUARD, WorkOutcomeDecision, classify_gate_transition_outcome,
        classify_work_transition_outcome, gate_capability_raw, gate_pass_capability_raw,
    };

    let graph = TaskGraph::try_new(vec![
        PlanTask::new(TaskId::from_str("T-A")?, TaskTitle::from_str("Build")?, TaskStatus::Pending),
        PlanTask::new(
            TaskId::from_str("T-B")?,
            TaskTitle::from_str("Deploy")?,
            TaskStatus::Pending,
        )
        .with_depends_on(vec![TaskId::from_str("T-A")?]),
    ])?;

    let max_tries = MaxTaskTries::DEFAULT;
    let compiled = graph.compile_with_mode(PlanFilter::All, CompileMode::GateLoop(max_tries))?;
    assert_eq!(compiled, graph.compile_with_gate_loop(PlanFilter::All, max_tries)?);
    assert_eq!(
        graph.compile_with_mode(PlanFilter::All, CompileMode::Direct)?,
        graph.compile(PlanFilter::All)?
    );
    assert_eq!(compiled.gate_loop_max_tries(), Some(max_tries));
    assert_eq!(compiled.workflow().net().transitions().len(), 18);
    assert_eq!(compiled.workflow().net().places().len(), 15);
    assert_eq!(gate_capability_raw(0), Some(2025));
    assert_eq!(gate_pass_capability_raw(0), Some(3049));

    let a_id = TaskId::from_str("T-A")?;
    let b_id = TaskId::from_str("T-B")?;
    let t1 = TaskTryNumber::FIRST;
    let t2 = TaskTryNumber::try_from_u8(2).ok_or("t2")?;
    let t3 = TaskTryNumber::try_from_u8(3).ok_or("t3")?;
    assert_eq!(classify_work_transition_outcome(WORK_DONE_GUARD), WorkOutcomeDecision::RouteToGate);
    assert_eq!(
        classify_work_transition_outcome(GuardTag::const_new::<2>()),
        WorkOutcomeDecision::HaltWithoutGate
    );
    assert_eq!(
        classify_gate_transition_outcome(TaskAttempt::try_new(t1, max_tries)?, GATE_FAIL_GUARD),
        GateRouteDecision::RetryNextAttempt(t2)
    );
    assert_eq!(
        classify_gate_transition_outcome(TaskAttempt::try_new(t3, max_tries)?, GATE_FAIL_GUARD),
        GateRouteDecision::HaltExhausted
    );

    let wf = compiled.workflow();
    let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, WORK_DONE_GUARD));
    let mut next_ev = 2u64;
    let mut fire_one =
        |marking: &mut symbiote_petri::Marking<ColoredToken<u64, u64>>, tr, tag| -> TestResult {
            let ev = next_ev;
            next_ev += 1;
            *marking =
                wf.fire(marking, tr, &[0], &ColoredToken::new(ev, ev, tag))?.marking().clone();
            Ok(())
        };

    let w1 = compiled.work_binding_for_task(&a_id, t1).ok_or("a w1")?;
    let g1 = compiled.gate_binding_for_task(&a_id, t1).ok_or("a g1")?;
    let p1 = compiled.gate_pass_binding_for_task(&a_id, t1).ok_or("a p1")?;
    assert_gate_loop_binding_bodies(w1, g1, p1, &a_id, t1, max_tries)?;
    let w2 = compiled.work_binding_for_task(&a_id, t2).ok_or("a w2")?;
    let g2 = compiled.gate_binding_for_task(&a_id, t2).ok_or("a g2")?;
    let p2 = compiled.gate_pass_binding_for_task(&a_id, t2).ok_or("a p2")?;
    let deploy_work = compiled.work_binding_for_task(&b_id, t1).ok_or("b w1")?;
    let deploy_gate = compiled.gate_binding_for_task(&b_id, t1).ok_or("b g1")?;
    let deploy_pass = compiled.gate_pass_binding_for_task(&b_id, t1).ok_or("b p1")?;

    // Try 1 fails gate -> routes to try 2 without enabling T-B.
    fire_one(&mut marking, w1.transition_id(), WORK_DONE_GUARD)?;
    fire_one(&mut marking, g1.transition_id(), GATE_FAIL_GUARD)?;
    assert!(!wf.is_enabled(&marking, deploy_work.transition_id(), &[0]));

    // Try 2 passes gate -> GatePass enables T-B -> T-B passes on try 1 -> root exit.
    fire_one(&mut marking, w2.transition_id(), WORK_DONE_GUARD)?;
    fire_one(&mut marking, g2.transition_id(), GATE_PASS_GUARD)?;
    let w3_tr = compiled.work_binding_for_task(&a_id, t3).ok_or("a w3")?.transition_id();
    assert!(matches!(
        wf.fire(&marking, w3_tr, &[0], &ColoredToken::new(99, 99, WORK_DONE_GUARD)),
        Err(FireError::GuardMismatch { .. })
    ));
    fire_one(&mut marking, p2.transition_id(), GATE_PASS_GUARD)?;
    fire_one(&mut marking, deploy_work.transition_id(), WORK_DONE_GUARD)?;
    fire_one(&mut marking, deploy_gate.transition_id(), GATE_PASS_GUARD)?;
    fire_one(&mut marking, deploy_pass.transition_id(), GATE_PASS_GUARD)?;
    assert_eq!(marking.count_at(wf.exit()), 1);
    Ok(())
}

fn assert_gate_loop_binding_bodies(
    work: &TaskBinding,
    gate: &TaskBinding,
    gate_pass: &TaskBinding,
    task_id: &TaskId,
    try_number: TaskTryNumber,
    max_tries: MaxTaskTries,
) -> TestResult {
    let expected_attempt = TaskAttempt::try_new(try_number, max_tries)?;
    assert!(expected_attempt.is_first_try());
    match work.body() {
        TaskBindingBody::Task(bound) => {
            assert_eq!(bound.task_id(), task_id);
            assert_eq!(bound.attempt(), Some(expected_attempt));
        }
        other => return Err(format!("expected TaskBindingBody::Task, got {other:?}").into()),
    }
    match gate.body() {
        TaskBindingBody::Gate(bound_gate) => {
            let rebuilt = BoundGate::try_new(
                bound_gate.capability_id(),
                bound_gate.task_id().clone(),
                bound_gate.attempt(),
            )?;
            assert_eq!(&rebuilt, bound_gate);
            assert_eq!(bound_gate.task_id(), task_id);
            assert_eq!(bound_gate.attempt(), expected_attempt);
        }
        other => return Err(format!("expected TaskBindingBody::Gate, got {other:?}").into()),
    }
    match gate_pass.body() {
        TaskBindingBody::GatePass(bound_pass) => {
            let rebuilt = BoundGatePass::try_new(
                bound_pass.capability_id(),
                bound_pass.task_id().clone(),
                bound_pass.attempt(),
            )?;
            assert_eq!(&rebuilt, bound_pass);
            assert_eq!(bound_pass.task_id(), task_id);
            assert_eq!(bound_pass.attempt(), expected_attempt);
        }
        other => return Err(format!("expected TaskBindingBody::GatePass, got {other:?}").into()),
    }
    #[cfg(feature = "serde")]
    {
        let fork = TaskBinding::plan_fork(TransitionId::const_new::<1>());
        let join = TaskBinding::plan_join(
            TransitionId::const_new::<2>(),
            JoinedLeaves::try_new(vec![TaskId::from_str("T-A")?, TaskId::from_str("T-B")?])?,
        );
        for binding in [&fork, work, gate, gate_pass, &join] {
            let json = serde_json::to_string(binding)?;
            assert_eq!(&serde_json::from_str::<TaskBinding>(&json)?, binding);
        }
    }
    Ok(())
}

/// Bound to `spec/features/plan.feature` (`@PLAN-04`, `T-BUG-PLAN-REFUSES-DAG-CHART-FIELDS`).
#[test]
fn task_fields_that_dag_chart_writes_are_accepted() {
    let fields = ["qualification_evidence: seen", "gh_pull_request: owner/repo#1"];
    let refused: Vec<String> = fields
        .into_iter()
        .filter_map(|field| {
            let plan = format!("tasks:\n- id: T-A\n  title: Do it\n  status: pending\n  {field}\n");
            TaskGraph::from_str(&plan).err().map(|err| err.to_string())
        })
        .collect();
    assert!(refused.is_empty(), "a field that dag-chart writes stops the plan: {refused:?}");
}

/// Bound to `spec/features/plan.feature` (`@PLAN-01`, `T-BUG-PLAN-REFUSES-NON-ASCII-TITLE`).
#[test]
fn text_fields_accept_letters_of_every_language() -> TestResult {
    let task = "tasks:\n- id: T-A\n  title: Do it\n  status: pending\n  description: Größe\n";
    assert!(TaskGraph::from_str(task).is_ok());
    let plans = [
        task.replace("Do it", "Größe prüfen — 日本語 / العربية / עברית / Кириллица"),
        format!("{task}  git_branch: dkubb/add/größe\n"),
        format!("{task}  git_worktree_path: /srv/größe/日本語/repo\n"),
        format!("{task}  assignee: José-María / 山田太郎\n"),
    ];
    let refused: Vec<String> = plans
        .iter()
        .filter_map(|plan| TaskGraph::from_str(plan).err().map(|err| err.to_string()))
        .collect();
    assert!(refused.is_empty(), "a letter that is not ASCII stops the plan: {refused:?}");

    // Direct domain construction accepts Unicode letters of every language.
    assert_eq!(
        TaskTitle::try_new("  Größe prüfen — 日本語  ".to_owned())?.as_str(),
        "Größe prüfen — 日本語"
    );
    assert_eq!(TaskBranch::try_new("  dkubb/add/größe  ".to_owned())?.as_str(), "dkubb/add/größe");
    assert_eq!(
        TaskWorktreePath::try_new("  /srv/josé/worktree-日本語  ".to_owned())?.as_str(),
        "/srv/josé/worktree-日本語"
    );
    assert_eq!(TaskAssignee::try_new("  山田太郎  ".to_owned())?.as_str(), "山田太郎");

    // Unsafe single-line characters fail closed across all four single-line domains
    // and escaped double-quoted YAML values.
    let unsafe_chars = [
        '\0', '\t', '\n', '\r', '\x1b', '\x7f', '\u{0080}', '\u{0085}', '\u{009b}', '\u{009f}',
        '\u{061c}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}', '\u{202a}', '\u{202b}',
        '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
    ];
    for ch in unsafe_chars {
        let sample = format!("a{ch}b");
        assert!(
            TaskTitle::try_new(sample.clone()).is_err(),
            "title must reject U+{:04X}",
            ch as u32
        );
        assert!(
            TaskBranch::try_new(sample.clone()).is_err(),
            "branch must reject U+{:04X}",
            ch as u32
        );
        assert!(
            TaskWorktreePath::try_new(sample.clone()).is_err(),
            "worktree path must reject U+{:04X}",
            ch as u32
        );
        assert!(TaskAssignee::try_new(sample).is_err(), "assignee must reject U+{:04X}", ch as u32);

        let escaped = format!("a\\u{:04x}b", ch as u32);
        for yaml in [
            format!("tasks:\n- id: T-A\n  title: \"{escaped}\"\n  status: pending\n"),
            format!(
                "tasks:\n- id: T-A\n  title: Ok\n  status: pending\n  git_branch: \"{escaped}\"\n"
            ),
            format!(
                "tasks:\n- id: T-A\n  title: Ok\n  status: pending\n  git_worktree_path: \"{escaped}\"\n"
            ),
            format!(
                "tasks:\n- id: T-A\n  title: Ok\n  status: pending\n  assignee: \"{escaped}\"\n"
            ),
        ] {
            assert!(
                TaskGraph::from_str(&yaml).is_err(),
                "YAML parser must reject U+{:04X} in single-line field",
                ch as u32
            );
        }
    }
    Ok(())
}

/// Bound to `spec/features/plan.feature` (`@PLAN-02`): blocked dependents are excluded from reported cycles.
#[test]
fn excludes_blocked_dependents_from_the_reported_cycle() -> TestResult {
    let yaml = "tasks:
- id: Publish
  title: Publish the build
  status: pending
  depends_on: [Build]
- id: Build
  title: Build the package
  status: pending
  depends_on: [Test]
- id: Test
  title: Test the package
  status: pending
  depends_on: [Build]
";
    let result = TaskGraph::from_str(yaml);
    assert_eq!(
        result,
        Err(PlanParseError::InvalidGraph(TaskGraphError::CycleDetected {
            cycle_members: vec![TaskId::from_str("Build")?, TaskId::from_str("Test")?],
        }))
    );
    let message = result.err().map_or_default(|error| error.to_string());
    assert!(message.contains("Build") && message.contains("Test"));
    assert!(
        !message.contains("Publish"),
        "cycle diagnostic names a task that only waits for the cycle: {message}"
    );
    Ok(())
}

/// Bound to `spec/features/plan.feature` (`@PLAN-07`).
///
/// `@PLAN-07` checks port limits in topological emission order (`PlanFork`, then tasks, then
/// `PlanJoin`), reports only the first overflow across all compilation modes, and phrases a
/// `PlanFork` overflow in plan terms (how many tasks can start at once, the maximum, and advice to
/// add a dependency).
#[test]
fn reports_fork_overflow_before_task_overflow() -> TestResult {
    let entry = |i: usize| {
        [
            "- id: R",
            &i.to_string(),
            "\n  title: Root\n  status: pending\n",
            "- id: L",
            &i.to_string(),
            "\n  title: Leaf\n  status: pending\n  depends_on: [R0]\n",
        ]
        .concat()
    };
    let yaml = ["tasks:\n".to_owned(), (0..=MAX_OUTPUT_PLACES).map(entry).collect()].concat();
    let graph = TaskGraph::from_str(&yaml)?;
    let one_try = MaxTaskTries::const_new::<1>();
    let modes = [CompileMode::Direct, CompileMode::GateLoop(one_try)];
    let errors = modes.map(|mode| graph.compile_with_mode(PlanFilter::All, mode).err());
    let trial_error = graph.compile_with_gate_trials(PlanFilter::All, one_try, |_| 1).err();
    let fork = Some(CompileError::OutputPortLimitExceeded {
        task_id: None,
        count: MAX_OUTPUT_PLACES + 1,
        max: MAX_OUTPUT_PLACES,
    });
    assert_eq!(errors, [fork.clone(), fork.clone()], "PlanFork must report overflow before R0");
    assert_eq!(trial_error, fork, "gate-trials mode must report PlanFork overflow before R0");
    let display = trial_error.ok_or("missing fork overflow error")?.to_string();
    assert_eq!(
        display,
        format!(
            "{} tasks can start at once, maximum is {}; add a dependency",
            MAX_OUTPUT_PLACES + 1,
            MAX_OUTPUT_PLACES
        )
    );
    Ok(())
}

/// Compiles a plan of `count` tasks that wait for nothing.
fn compile_ready_tasks(count: usize) -> Result<usize, Box<dyn Error>> {
    let tasks: Vec<String> = (0..count)
        .map(|task| format!("- id: T-{task}\n  title: Ready\n  status: pending\n"))
        .collect();
    let yaml = format!("tasks:\n{}", tasks.concat());
    let compiled = parse_plan_yaml(&PlanYaml::try_new(yaml)?)?.compile(PlanFilter::Runnable)?;
    fire_topologically(&compiled)?;
    Ok(compiled.task_order().len())
}

/// Tasks that are ready and wait for a free worker are normal. The capacity limits how many run at
/// once, not how many may be ready.
///
/// Known flaw: `T-CHANGE-PLAN-TO-HOLD-MORE-READY-TASKS`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a plan with 65 ready tasks was refused")]
fn a_plan_may_have_more_than_64_ready_tasks() {
    let most = compile_ready_tasks(64);
    assert!(matches!(most, Ok(64)), "setup: {most:?}");
    let more = compile_ready_tasks(65);
    assert!(matches!(more, Ok(65)), "a plan with 65 ready tasks was refused: {more:?}");
}

/// Bound to `spec/features/plan.feature` (`@PLAN-13`).
#[test]
fn gate_trials_follow_dependencies_and_precede_only_the_first_try() -> TestResult {
    use symbiote_plan::{GATE_FAIL_GUARD, GATE_PASS_GUARD};

    let a = TaskId::from_str("T-A")?;
    let b = TaskId::from_str("T-B")?;
    let graph = TaskGraph::try_new(vec![
        PlanTask::new(a.clone(), TaskTitle::from_str("Build")?, TaskStatus::Pending),
        PlanTask::new(b.clone(), TaskTitle::from_str("Fix")?, TaskStatus::Pending)
            .with_depends_on(vec![a]),
    ])?;
    let tries = MaxTaskTries::const_new::<2>();
    let compiled = graph
        .compile_with_gate_trials(PlanFilter::All, tries, |id| if *id == b { 2 } else { 0 })?;

    let wf = compiled.workflow();
    assert_eq!(wf.net().transitions().len(), 14);
    assert_eq!(wf.net().places().len(), 13);
    let steps = compiled.bindings_for_task(&b);
    assert_eq!(steps.len(), 8);
    for trial in &steps[..2] {
        assert_eq!(trial.kind(), PlanStepKind::GateTrial);
        assert_eq!(trial.attempt(), None);
        assert_eq!(trial.capability_id().as_u16(), 4072 + trial.transition_id().as_u16());
    }
    let pass = GATE_PASS_GUARD;
    let fail = GATE_FAIL_GUARD;
    let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, pass));
    let route = [
        (1, pass),
        (2, pass),
        (3, pass),
        (7, fail),
        (8, fail),
        (9, pass),
        (10, fail),
        (12, pass),
        (13, pass),
        (14, pass),
    ];
    for (number, tag) in route {
        let tr = TransitionId::try_from_u16(number).ok_or("transition")?;
        let event = u64::from(number) + 1;
        if number == 7 || number == 8 {
            let refused = wf.fire(&marking, tr, &[0], &ColoredToken::new(event, event, pass))?;
            let next = TransitionId::try_from_u16(number + 1).ok_or("next")?;
            assert!(
                wf.fire(refused.marking(), next, &[0], &ColoredToken::new(50, 50, fail)).is_err()
            );
        }
        marking =
            wf.fire(&marking, tr, &[0], &ColoredToken::new(event, event, tag))?.marking().clone();
    }
    assert_eq!(marking.count_at(wf.exit()), 1);
    Ok(())
}
