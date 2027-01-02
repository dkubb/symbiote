use core::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_adapter_cli::FakeProcessRunner;
use symbiote_scheduler::Capacity;

use crate::execute_plan_with_spawner_and_clock;

use super::{
    BlockedPollCount, MAX_TOTAL_BLOCKED_POLLS, PlanExecutionOutput, build_plan_router,
    compiled_binding_for_job, format_fact_progress_ndjson,
    format_fact_progress_ndjson_with_diagnostic, load_and_compile_plan,
    validate_concurrent_write_workdirs,
};

fn execute_plan_with_spawner<S, P, O>(
    options: &RunPlanOptions,
    spawner: S,
    sleep: P,
    progress: O,
) -> Result<PlanExecutionOutput, crate::session::AppError>
where
    S: symbiote_adapter_cli::ProcessSpawner,
    P: FnMut(core::time::Duration),
    O: FnMut(&str),
{
    execute_plan_with_spawner_and_clock(
        options,
        spawner,
        std::sync::Arc::new(symbiote_runtime::ManualClock::new()),
        sleep,
        progress,
    )
}
use crate::cli::{
    CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks, OutputFormat, PlanCapacity,
    PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode, RunPlanOptions,
};

static PROP_PLAN_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_PROP_PLAN_ATTEMPTS: usize = 64;

struct PropPlanDir(PathBuf);

impl PropPlanDir {
    fn new() -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), &PROP_PLAN_COUNTER, MAX_PROP_PLAN_ATTEMPTS)
    }

    fn create_in(base: &Path, counter: &AtomicU64, max_attempts: usize) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-plan-prop-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "failed to create exclusive prop plan dir under `{}` after {max_attempts} attempts",
                base.display()
            ),
        ))
    }
}

impl Drop for PropPlanDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

mod execute_plan_with_ports {
    use proptest::prelude::*;
    use symbiote::{PlanExecutionOutput, ResumeMode};
    use symbiote_scheduler::Capacity;

    use super::super::tests::execute_plan_with_ports::{
        DONE, PARALLEL, REMEDIATE, check_preflight, gated_task, options, run,
    };
    use super::PropPlanDir;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[cfg(feature = "sim")]
        #[test]
        fn unconfirmed_stop_uses_the_run_clock(poll_ms in 1u16..=250, polls in 16usize..=48) {
            use super::super::tests::execute_plan_with_ports::check_unconfirmed_stop;
            use symbiote::OutputFormat::{Json, Text};
            let dir = PropPlanDir::new()?;
            check_unconfirmed_stop(&dir.0, poll_ms, 3, true, Text)?;
            check_unconfirmed_stop(&dir.0, poll_ms, polls, true, Text)?;
            check_unconfirmed_stop(&dir.0, poll_ms, polls, false, Json)?;
        }

        #[cfg(feature = "sim")]
        #[test]
        fn warns_only_after_the_gate_exhausts_stop_attempts(polls in 620usize..=680) {
            use super::super::tests::execute_plan_with_ports::check_gate_notice;
            use symbiote::OutputFormat::{Json, Text};
            let dir = PropPlanDir::new()?;
            check_gate_notice(&dir.0, 3, Text)?;
            check_gate_notice(&dir.0, polls, Text)?;
            check_gate_notice(&dir.0, polls, Json)?;
        }

        #[cfg(feature = "sim")]
        #[test]
        fn reports_idle_expansions_without_a_task_warning(seconds in 2u16..=59) {
            super::super::tests::execute_plan_with_ports::check_silent_expansion(seconds)?;
        }

        #[cfg(feature = "sim")]
        #[test]
        fn runner_stops_the_gate_and_the_next_try_at_their_own_limits(seconds in 1u16..=3_600) {
            for late_poll in [false, true] {
                let dir = PropPlanDir::new()?;
                super::super::tests::execute_plan_with_ports::check_runner_limits(&dir.0, seconds, late_poll)?;
            }
        }

        #[cfg(feature = "sim")]
        #[test]
        fn timed_out_work_uses_the_remaining_gate_attempts(seconds in 1u16..=3_600) {
            for (finishes, passes) in [(true, true), (true, false), (false, false)] {
                let dir = PropPlanDir::new()?;
                super::super::tests::execute_plan_with_ports::check_timeout_feedback(
                    &dir.0, seconds, finishes, passes,
                )?;
            }
        }

        #[test]
        fn liveness_does_not_shorten_the_wall_clock_budget(seconds in 1u16..=3600) {
            let opts = options(&[
                "run-plan", PARALLEL, "--catalog", "starter",
                "--liveness-timeout-secs", &seconds.to_string(),
            ])?;
            let mut budgets = Vec::new();
            let output = run(&opts, &[REMEDIATE, DONE, DONE], &mut budgets)?;
            prop_assert!(matches!(output, PlanExecutionOutput::Executed(s)
                if s.splices_admitted.as_usize() == 1));
            prop_assert_eq!(budgets, [(3600, 3_600_000); 3]);
        }

        #[test]
        fn task_and_gate_budgets_are_independent_of_retry_count(tries in 1u8..=8) {
            let dir = PropPlanDir::new()?;
            let mut opts = gated_task(&dir.0, tries)?;
            let mut budgets = Vec::new();
            let output = run(&opts, &[DONE, ""], &mut budgets)?;
            prop_assert!(matches!(output, PlanExecutionOutput::Executed(s)
                if s.state_dir == opts.state_dir));
            prop_assert_eq!(&budgets, &[(3600, 3_600_000); 2]);

            opts.resume = ResumeMode::Resume;
            budgets.clear();
            let resumed = run(&opts, &[], &mut budgets)?;
            prop_assert!(matches!(resumed, PlanExecutionOutput::Executed(s)
                if s.resume == ResumeMode::Resume));
            prop_assert_eq!(budgets, []);
        }

        #[test]
        fn rejects_incompatible_modes_and_excess_capacity(cap in 2u16..=64, excess in 65u16..=1024) {
            let parallel = Capacity::try_new(cap.try_into()?)?;
            let excessive = Capacity::try_new(excess.try_into()?)?;
            check_preflight(parallel, excessive)?;
        }
    }
}

mod blocked_poll_count {
    use super::*;

    mod checked_increment {
        use super::*;

        proptest! {
            #[test]
            fn advances_below_cap_and_returns_none_at_cap(raw in 0u64..=MAX_TOTAL_BLOCKED_POLLS) {
                let Ok(count) = BlockedPollCount::try_new(raw) else {
                    return Err(TestCaseError::fail("raw within 0..=MAX_TOTAL_BLOCKED_POLLS must construct"));
                };
                if raw < MAX_TOTAL_BLOCKED_POLLS {
                    prop_assert_eq!(count.checked_increment().map(BlockedPollCount::as_u64), Some(raw + 1));
                } else {
                    prop_assert_eq!(count.checked_increment(), None);
                }
            }
        }
    }
}

mod compiled_binding_for_job {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn rejects_non_root_scopes_and_mismatched_capabilities(
            scope_raw in 1u64..=8,
            tr_raw in 1u16..=6,
            cap_raw in prop::option::of(prop_oneof![
                Just(1u16),
                Just(2u16),
                1001u16..=1004,
                9000u16..=9005,
            ]),
        ) {
            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let file_path = tmp.0.join("diamond.yaml");
            let yaml = "\
tasks:
- id: T-A
  title: Branch A
  status: pending
- id: T-B
  title: Branch B
  status: pending
- id: T-C
  title: Merge C
  status: pending
  depends_on:
  - T-A
  - T-B
";
            prop_assert!(fs::write(&file_path, yaml).is_ok());
            let (Some(raw), Some(scope), Some(tr)) = (
                file_path.to_str(),
                symbiote_kernel::ScopeInstanceId::try_from_u64(scope_raw),
                symbiote_petri::TransitionId::try_from_u16(tr_raw),
            ) else {
                return Err(TestCaseError::fail("failed to construct path/scope/transition"));
            };
            let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable) else {
                return Err(TestCaseError::fail("failed to compile diamond plan"));
            };
            let cap = cap_raw.and_then(symbiote_kernel::CapabilityId::try_from_u16);
            let actual = compiled_binding_for_job(&compiled, scope, tr, cap);
            if scope == symbiote_kernel::ROOT_SCOPE_ID {
                let expected = compiled
                    .binding_for_transition(tr)
                    .filter(|b| cap.is_none_or(|c| b.capability_id() == c));
                prop_assert_eq!(actual, expected);
            } else {
                prop_assert_eq!(actual, None);
            }
        }
    }
}

mod format_fact_progress_ndjson {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn emits_null_plan_metadata_for_all_non_root_job_created_facts(
            scope_raw in 1u64..=8,
            tr_raw in 1u16..=6,
        ) {
            let tmp = PropPlanDir::new();
            prop_assert!(tmp.is_ok());
            if let Ok(tmp) = tmp {
                let file_path = tmp.0.join("diamond.yaml");
                let yaml = "\
tasks:
- id: T-A
  title: Branch A
  status: pending
- id: T-B
  title: Branch B
  status: pending
";
                prop_assert!(fs::write(&file_path, yaml).is_ok());
                let raw = file_path.to_str();
                let scope = symbiote_kernel::ScopeInstanceId::try_from_u64(scope_raw);
                let tr = symbiote_petri::TransitionId::try_from_u16(tr_raw);
                let e1 = symbiote_event_log::EventId::try_new(1, 1);
                prop_assert!(raw.is_some());
                prop_assert!(scope.is_some());
                prop_assert!(tr.is_some());
                prop_assert!(e1.is_ok());
                if let (Some(raw), Some(scope), Some(tr), Ok(e1)) = (raw, scope, tr, e1) {
                    let plan_path = PlanPath::try_new(raw.to_owned());
                    prop_assert!(plan_path.is_ok());
                    if let Ok(plan_path) = plan_path {
                        let compiled =
                            load_and_compile_plan(&plan_path, PlanFilterMode::Runnable);
                        prop_assert!(compiled.is_ok());
                        if let Ok(compiled) = compiled {
                            let tok = symbiote_kernel::KernelToken::new(
                                e1,
                                symbiote_context::ContextId::const_new::<1>(),
                                symbiote_petri::GuardTag::const_new::<1>(),
                            );
                            let mut log = symbiote_event_log::EventLog::new();
                            let accepted = log.restore_accepted(
                                e1,
                                symbiote_kernel::Fact::JobCreated {
                                    scope,
                                    revision: symbiote_kernel::INITIAL_REVISION_ID,
                                    job: symbiote_kernel::JobId::const_new::<1>(),
                                    transition: tr,
                                    input_tokens: vec![(
                                        symbiote_petri::PortKind::Dependency,
                                        tok,
                                    )],
                                    causes: vec![],
                                },
                            );
                            prop_assert!(accepted.is_ok());
                            if let Ok(accepted) = accepted {
                                let line = format_fact_progress_ndjson(&accepted, &compiled);
                                prop_assert!(!line.contains('\n'));
                                let parsed = serde_json::from_str::<serde_json::Value>(&line);
                                prop_assert!(parsed.is_ok());
                                if let Ok(val) = parsed {
                                    prop_assert_eq!(val["format_version"].as_u64(), Some(1));
                                    prop_assert_eq!(val["scope_id"].as_u64(), Some(scope_raw));
                                    prop_assert_eq!(
                                        val["transition_id"].as_u64(),
                                        Some(u64::from(tr_raw))
                                    );
                                    let expected =
                                        compiled_binding_for_job(&compiled, scope, tr, None);
                                    let expected_step_kind =
                                        expected.map_or(serde_json::Value::Null, |b| {
                                            serde_json::Value::String(
                                                b.kind().as_str().to_owned(),
                                            )
                                        });
                                    let expected_task_id = expected
                                        .and_then(symbiote_plan::TaskBinding::task_id)
                                        .map_or(serde_json::Value::Null, |id| {
                                            serde_json::Value::String(id.as_str().to_owned())
                                        });
                                    prop_assert_eq!(
                                        val.get("step_kind"),
                                        Some(&expected_step_kind)
                                    );
                                    prop_assert_eq!(
                                        val.get("task_id"),
                                        Some(&expected_task_id)
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

mod format_fact_progress_ndjson_with_diagnostic {
    use symbiote_adapter_cli::{
        CliFailureClass, CliFailureDiagnostic, CliFailureSummary, ExitCode, ProcessExit,
    };
    use symbiote_kernel::FailureKind;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn emits_structured_failure_fields_for_all_reasons_and_diagnostics(
            reason_idx in 0usize..4,
            class_idx in prop::option::of(0usize..CliFailureClass::members().len()),
            exit_raw in prop::option::of(1u8..=255),
            detail_raw in prop::option::of("[a-zA-Z0-9 _.:/-]{1,40}"),
        ) {
            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let file_path = tmp.0.join("single.yaml");
            let yaml = "tasks:\n- id: T-1\n  title: Task 1\n  status: pending\n";
            prop_assert!(fs::write(&file_path, yaml).is_ok());
            let (Some(raw), Ok(e1)) =
                (file_path.to_str(), symbiote_event_log::EventId::try_new(1, 1))
            else {
                return Err(TestCaseError::fail("invalid path or EventId"));
            };
            let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable) else {
                return Err(TestCaseError::fail("failed to compile plan"));
            };
            let reason = FailureKind::members()[reason_idx];
            let diag = class_idx.and_then(|idx| {
                let class = CliFailureClass::members()[idx];
                let exit = if class == CliFailureClass::ProcessExit {
                    Some(
                        exit_raw
                            .map(ExitCode::new)
                            .filter(|c| c.as_u8() != 0)
                            .map_or(ProcessExit::Signaled, ProcessExit::Exited),
                    )
                } else {
                    None
                };
                let detail = detail_raw
                    .as_ref()
                    .and_then(|s| CliFailureSummary::try_new(s.clone()).ok());
                CliFailureDiagnostic::try_new(class, exit, detail).ok()
            });
            let mut log = symbiote_event_log::EventLog::new();
            let Ok(accepted) = log.restore_accepted(
                e1,
                symbiote_kernel::Fact::JobFailed {
                    job: symbiote_kernel::JobId::const_new::<1>(),
                    reason,
                    causes: vec![],
                },
            ) else {
                return Err(TestCaseError::fail("failed to restore accepted JobFailed"));
            };
            let line = format_fact_progress_ndjson_with_diagnostic(
                &accepted,
                &compiled,
                diag.as_ref(),
            );
            prop_assert!(!line.contains('\n'));
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                return Err(TestCaseError::fail("failed to parse NDJSON line"));
            };
            prop_assert_eq!(val["format_version"].as_u64(), Some(1));
            prop_assert_eq!(val["event"].as_str(), Some("job_failed"));
            prop_assert_eq!(val["reason"].as_str(), Some(reason.as_str()));
            let expected_class = diag.as_ref().map_or(reason.as_str(), |d| d.class().as_str());
            prop_assert_eq!(val["failure_class"].as_str(), Some(expected_class));
            let expected_exit = diag
                .as_ref()
                .and_then(CliFailureDiagnostic::exit)
                .and_then(ProcessExit::exit_code)
                .map_or(serde_json::Value::Null, |c| {
                    serde_json::Value::from(u64::from(c.as_u8()))
                });
            prop_assert_eq!(val.get("exit_code"), Some(&expected_exit));
            prop_assert!(val["diagnostic"].as_str().is_some_and(|s| !s.is_empty()));
            if let Some(d) = diag.as_ref() {
                prop_assert_eq!(val["diagnostic"].as_str(), Some(d.summary()));
            }
        }
    }
}

mod build_plan_router {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn resolves_any_relative_worktree_under_plan_parent_dir(
            wt_name in "wt-[a-z0-9]{1,12}",
        ) {
            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let plan_dir = tmp.0.join("nested");
            prop_assert!(fs::create_dir_all(&plan_dir).is_ok());
            let file_path = plan_dir.join("plan.yaml");
            let yaml = format!(
                "tasks:\n- id: T-1\n  title: Task 1\n  status: pending\n  git_worktree_path: {wt_name}\n"
            );
            prop_assert!(fs::write(&file_path, yaml).is_ok());
            let Some(raw) = file_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 plan path"));
            };
            let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable) else {
                return Err(TestCaseError::fail("failed to compile plan"));
            };
            let Ok((router, steps)) = build_plan_router(&plan_path, &compiled, ExecutionMode::DryRun)
            else {
                return Err(TestCaseError::fail("failed to build plan router"));
            };
            let Ok(canon_plan_dir) = fs::canonicalize(&plan_dir) else {
                return Err(TestCaseError::fail("failed to canonicalize plan dir"));
            };
            let expected = canon_plan_dir.join(&wt_name);
            prop_assert_eq!(
                steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                expected.to_str()
            );
            let root_key = symbiote_adapter_cli::TaskRouteKey::root(
                steps[0].transition_id(),
                steps[0].capability_id(),
            );
            let child_key = symbiote_adapter_cli::TaskRouteKey::new(
                symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                steps[0].transition_id(),
                steps[0].capability_id(),
            );
            prop_assert!(router.get(root_key).is_some());
            prop_assert_eq!(router.get(child_key), None);
        }
    }
}

mod execute_plan_with_spawner_and_clock {
    use super::*;

    #[test]
    fn prop_plan_dir_preserves_preexisting_marker_on_collision_and_early_error() {
        let sandbox = PropPlanDir::new();
        assert!(sandbox.is_ok());
        if let Ok(sandbox) = sandbox {
            let pid = std::process::id();
            let colliding = sandbox.0.join(format!("symbiote-plan-prop-{pid}-0"));
            let marker = colliding.join("owner");
            assert!(fs::create_dir(&colliding).is_ok());
            assert!(fs::write(&marker, b"previous owner").is_ok());

            assert!(PropPlanDir::create_in(&sandbox.0, &AtomicU64::new(0), 1).is_err());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            let owned = PropPlanDir::create_in(&sandbox.0, &AtomicU64::new(0), 4);
            assert!(owned.is_ok());
            if let Ok(dir) = owned {
                let owned_path = dir.0.clone();
                let bad_file = owned_path.join("bad.yaml");
                assert!(fs::write(&bad_file, "not: [valid").is_ok());
                let raw = bad_file.to_str();
                assert!(raw.is_some());
                if let Some(raw) = raw {
                    let plan_path = PlanPath::try_new(raw.to_owned());
                    assert!(plan_path.is_ok());
                    if let Ok(plan_path) = plan_path {
                        assert!(
                            load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).is_err()
                        );
                    }
                }
                drop(dir);
                assert!(!owned_path.exists());
            }
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn dry_run_compiles_any_parallel_fan_of_pending_tasks_deterministically(
            count in 1usize..=8,
            cap in 1usize..=8,
        ) {
            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let mut yaml = String::from("tasks:\n");
            for idx in 1..=count {
                let _ = writeln!(yaml, "- id: T-{idx}\n  title: Task {idx}\n  status: pending");
            }
            let file_path = tmp.0.join("plan.yaml");
            prop_assert!(fs::write(&file_path, yaml).is_ok());
            let (Some(raw), Some(capacity)) = (file_path.to_str(), Capacity::try_from_usize(cap)) else {
                return Err(TestCaseError::fail("invalid path or capacity"));
            };
            let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let base_opts = RunPlanOptions {
                plan_path,
                provider: CliProviderChoice::Agy,
                worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                env_passthrough: crate::CliEnvPassthrough::empty(),
                model: None,
                capacity: PlanCapacity::Explicit(capacity),
                filter: PlanFilterMode::Runnable,
                catalog: crate::cli::CatalogMode::None,
                state_dir: None,
                resume: ResumeMode::Fresh,
                execution_mode: ExecutionMode::DryRun,
                max_ticks: MaxTicks::const_new::<256>(),
                poll_ms: PollIntervalMs::const_new::<1>(),
                max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
                task_timeout: None,
                liveness_timeout_secs: None,
                build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                gate_config: None,
                format: OutputFormat::Json,
            };
            for (catalog, worker_mode, expect_err_field) in [
                (
                    crate::cli::CatalogMode::None,
                    symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                    None,
                ),
                (
                    crate::cli::CatalogMode::None,
                    symbiote_adapter_cli::CliExecutionMode::WorkspaceWrite,
                    (count > 1 && cap > 1).then_some("working_dir"),
                ),
                (
                    crate::cli::CatalogMode::Starter,
                    symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                    None,
                ),
                (
                    crate::cli::CatalogMode::Starter,
                    symbiote_adapter_cli::CliExecutionMode::WorkspaceWrite,
                    Some("catalog"),
                ),
            ] {
                let case_opts = RunPlanOptions { worker_mode, catalog, ..base_opts.clone() };
                let mut runner = FakeProcessRunner::new();
                let out = execute_plan_with_spawner(
                    &case_opts,
                    crate::SyncRunnerSpawner(&mut runner),
                    |_| {},
                    |_| {},
                );
                if let Some(expected_field) = expect_err_field {
                    let matches_err = matches!(
                        out,
                        Err(crate::AppError::InvalidConfig { field, .. })
                            if field == expected_field
                    );
                    prop_assert!(matches_err);
                } else {
                    let Ok(PlanExecutionOutput::DryRun(dry)) = out else {
                        return Err(TestCaseError::fail(format!(
                            "expected DryRun output, got {out:?}"
                        )));
                    };
                    prop_assert_eq!(dry.task_count.as_usize(), count);
                    let expected_synthetic = usize::from(count > 1) * 2;
                    prop_assert_eq!(dry.transition_count.as_usize(), count + expected_synthetic);
                    prop_assert_eq!(dry.has_plan_fork.is_present(), count > 1);
                    prop_assert_eq!(dry.has_plan_join.is_present(), count > 1);
                }
            }
        }

        #[test]
        fn failed_fresh_binding_commit_rolls_back_empty_logs_for_any_task_count(
            count in 1usize..=4,
            fail_commit in any::<bool>(),
        ) {
            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let mut yaml = String::from("tasks:\n");
            for idx in 1..=count {
                let _ = writeln!(yaml, "- id: T-{idx}\n  title: Task {idx}\n  status: pending");
            }
            let file_path = tmp.0.join("plan.yaml");
            prop_assert!(fs::write(&file_path, yaml).is_ok());
            let Some(raw) = file_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 plan path"));
            };
            let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let state_path = tmp.0.join("state");
            prop_assert!(fs::create_dir(&state_path).is_ok());
            let Some(state_raw) = state_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 state path"));
            };
            let Ok(state_dir) = crate::cli::StateDirPath::try_new(state_raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid StateDirPath"));
            };
            let opts = RunPlanOptions {
                plan_path: plan_path.clone(),
                provider: CliProviderChoice::Agy,
                worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                model: None,
                capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
                filter: PlanFilterMode::Runnable,
                catalog: crate::cli::CatalogMode::None,
                state_dir: Some(state_dir.clone()),
                resume: ResumeMode::Fresh,
                execution_mode: ExecutionMode::Execute,
                max_ticks: MaxTicks::const_new::<256>(),
                poll_ms: PollIntervalMs::const_new::<1>(),
                max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
                task_timeout: None,
                liveness_timeout_secs: None,
                build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                gate_config: None,
                format: OutputFormat::Json,
            };
            let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
            else {
                return Err(TestCaseError::fail("failed to compile plan"));
            };
            let Ok((_, steps, base_dir)) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            ) else {
                return Err(TestCaseError::fail("failed to build plan router"));
            };
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let Ok(encoded) = super::super::SerializedPlanBindings::try_encode(&bindings)
            else {
                return Err(TestCaseError::fail("failed to encode bindings"));
            };
            let Ok(init_ctx) = super::super::initial_plan_context(&opts) else {
                return Err(TestCaseError::fail("failed to build initial context"));
            };

            let res = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &state_dir,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |_| {
                    if fail_commit {
                        Err(crate::session::AppError::Io {
                            operation: "simulated commit",
                            detail: "injected failure".to_owned(),
                        })
                    } else {
                        Ok(())
                    }
                },
            );
            if fail_commit {
                prop_assert!(res.is_err());
                prop_assert!(!state_path.join("event_log.jsonl").exists());
                prop_assert!(!state_path.join("contexts.jsonl").exists());
                prop_assert!(!state_path.join("plan_bindings.json").exists());
            } else {
                let Ok((store, ctx_log, _)) = res else {
                    return Err(TestCaseError::fail("expected fresh open to succeed"));
                };
                prop_assert!(state_path.join("event_log.jsonl").is_file());
                prop_assert!(state_path.join("contexts.jsonl").is_file());
                prop_assert!(state_path.join("plan_bindings.json").is_file());
                drop((store, ctx_log));
            }
        }

        #[test]
        fn persisted_plan_bindings_catalog_rejects_null_and_unknown_values(
            unknown in "[a-z0-9_-]{1,20}".prop_filter(
                "exclude valid catalog modes",
                |s| s != "none" && s != "starter"
            ),
        ) {
            let path = Path::new("plan_bindings.json");
            let omitted = br#"{"filter":"runnable","bindings":[]}"#;
            let parsed_omitted = super::super::decode_plan_bindings_bytes(omitted, path);
            prop_assert!(parsed_omitted.is_ok());
            let catalog_of = |rc: &super::super::PersistedRunConfig| match rc {
                super::super::PersistedRunConfig::Typed(c) => c.catalog,
                super::super::PersistedRunConfig::Legacy(c) => c.catalog,
            };
            if let Ok(bindings) = parsed_omitted {
                prop_assert_eq!(catalog_of(&bindings.run_config), crate::cli::CatalogMode::None);
            }

            let explicit_null = br#"{"filter":"runnable","catalog":null,"bindings":[]}"#;
            prop_assert!(super::super::decode_plan_bindings_bytes(explicit_null, path).is_err());

            let bad_json = format!(
                "{{\"filter\":\"runnable\",\"catalog\":\"{unknown}\",\"bindings\":[]}}"
            );
            prop_assert!(
                super::super::decode_plan_bindings_bytes(bad_json.as_bytes(), path).is_err()
            );

            for &mode in crate::cli::CatalogMode::members() {
                let valid_json = format!(
                    "{{\"filter\":\"runnable\",\"catalog\":\"{}\",\"bindings\":[]}}",
                    mode.as_str()
                );
                let decoded = super::super::decode_plan_bindings_bytes(valid_json.as_bytes(), path);
                prop_assert_eq!(decoded.ok().map(|b| catalog_of(&b.run_config)), Some(mode));
            }
        }

        #[cfg(unix)]
        #[test]
        fn directory_replacement_before_commit_preserves_any_replacement_session(
            populated in any::<bool>(),
            sentinel in "[a-z0-9]{4,24}",
        ) {
            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let file_path = tmp.0.join("plan.yaml");
            prop_assert!(
                fs::write(&file_path, "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n")
                    .is_ok()
            );
            let Some(raw) = file_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 plan path"));
            };
            let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let state_path = tmp.0.join("state");
            let old_path = tmp.0.join("old");
            let other_path = tmp.0.join("other");
            prop_assert!(fs::create_dir(&state_path).is_ok());
            prop_assert!(fs::create_dir(&other_path).is_ok());
            let ev_bytes = format!("{{\"sentinel\":\"{sentinel}-ev\"}}\n").into_bytes();
            let ctx_bytes = format!("{{\"sentinel\":\"{sentinel}-ctx\"}}\n").into_bytes();
            let bind_bytes = format!("{{\"sentinel\":\"{sentinel}-bind\"}}").into_bytes();
            if populated {
                prop_assert!(fs::write(other_path.join("event_log.jsonl"), &ev_bytes).is_ok());
                prop_assert!(fs::write(other_path.join("contexts.jsonl"), &ctx_bytes).is_ok());
                prop_assert!(
                    fs::write(other_path.join("plan_bindings.json"), &bind_bytes).is_ok()
                );
            }
            let Some(state_raw) = state_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 state path"));
            };
            let Ok(state_dir) = crate::cli::StateDirPath::try_new(state_raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid StateDirPath"));
            };
            let opts = RunPlanOptions {
                plan_path: plan_path.clone(),
                provider: CliProviderChoice::Agy,
                worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                model: None,
                capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
                filter: PlanFilterMode::Runnable,
                catalog: crate::cli::CatalogMode::None,
                state_dir: Some(state_dir.clone()),
                resume: ResumeMode::Fresh,
                execution_mode: ExecutionMode::Execute,
                max_ticks: MaxTicks::const_new::<256>(),
                poll_ms: PollIntervalMs::const_new::<1>(),
                max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
                task_timeout: None,
                liveness_timeout_secs: None,
                build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                gate_config: None,
                format: OutputFormat::Json,
            };
            let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
            else {
                return Err(TestCaseError::fail("failed to compile plan"));
            };
            let Ok((_, steps, base_dir)) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            ) else {
                return Err(TestCaseError::fail("failed to build plan router"));
            };
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let Ok(encoded) = super::super::SerializedPlanBindings::try_encode(&bindings)
            else {
                return Err(TestCaseError::fail("failed to encode bindings"));
            };
            let Ok(init_ctx) = super::super::initial_plan_context(&opts) else {
                return Err(TestCaseError::fail("failed to build initial context"));
            };
            let res = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &state_dir,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |canonical_dir| {
                    fs::rename(canonical_dir, &old_path)
                        .and_then(|()| fs::rename(&other_path, canonical_dir))
                        .map_err(|err| crate::session::AppError::Io {
                            operation: "swap prop dir",
                            detail: err.to_string(),
                        })
                },
            );
            prop_assert!(res.is_err());
            if populated {
                prop_assert_eq!(fs::read(state_path.join("event_log.jsonl")).ok(), Some(ev_bytes));
                prop_assert_eq!(fs::read(state_path.join("contexts.jsonl")).ok(), Some(ctx_bytes));
                prop_assert_eq!(
                    fs::read(state_path.join("plan_bindings.json")).ok(),
                    Some(bind_bytes)
                );
            } else {
                prop_assert!(!state_path.join("event_log.jsonl").exists());
                prop_assert!(!state_path.join("contexts.jsonl").exists());
                prop_assert!(!state_path.join("plan_bindings.json").exists());
            }
        }

        #[cfg(unix)]
        #[test]
        fn post_publication_drift_rolls_back_bindings_and_preserves_replacements(
            swap_dir in any::<bool>(),
            sentinel in "[a-z0-9]{4,24}",
        ) {
            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let file_path = tmp.0.join("plan.yaml");
            prop_assert!(
                fs::write(&file_path, "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n")
                    .is_ok()
            );
            let Some(raw) = file_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 plan path"));
            };
            let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let state_path = tmp.0.join("state");
            let old_path = tmp.0.join("old");
            let other_path = tmp.0.join("other");
            prop_assert!(fs::create_dir(&state_path).is_ok());
            let ev_bytes = format!("{{\"sentinel\":\"{sentinel}-ev\"}}\n").into_bytes();
            let ctx_bytes = format!("{{\"sentinel\":\"{sentinel}-ctx\"}}\n").into_bytes();
            let bind_bytes = format!("{{\"sentinel\":\"{sentinel}-bind\"}}").into_bytes();
            if swap_dir {
                prop_assert!(fs::create_dir(&other_path).is_ok());
                prop_assert!(fs::write(other_path.join("event_log.jsonl"), &ev_bytes).is_ok());
                prop_assert!(fs::write(other_path.join("contexts.jsonl"), &ctx_bytes).is_ok());
                prop_assert!(
                    fs::write(other_path.join("plan_bindings.json"), &bind_bytes).is_ok()
                );
            }
            let Some(state_raw) = state_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 state path"));
            };
            let Ok(state_dir) = crate::cli::StateDirPath::try_new(state_raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid StateDirPath"));
            };
            let opts = RunPlanOptions {
                plan_path: plan_path.clone(),
                provider: CliProviderChoice::Agy,
                worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                env_passthrough: crate::CliEnvPassthrough::empty(),
                model: None,
                capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
                filter: PlanFilterMode::Runnable,
                catalog: crate::cli::CatalogMode::None,
                state_dir: Some(state_dir.clone()),
                resume: ResumeMode::Fresh,
                execution_mode: ExecutionMode::Execute,
                max_ticks: MaxTicks::const_new::<256>(),
                poll_ms: PollIntervalMs::const_new::<1>(),
                max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
                task_timeout: None,
                liveness_timeout_secs: None,
                build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                gate_config: None,
                format: OutputFormat::Json,
            };
            let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable)
            else {
                return Err(TestCaseError::fail("failed to compile plan"));
            };
            let Ok((_, steps, base_dir)) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            ) else {
                return Err(TestCaseError::fail("failed to build plan router"));
            };
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let Ok(encoded) = super::super::SerializedPlanBindings::try_encode(&bindings)
            else {
                return Err(TestCaseError::fail("failed to encode bindings"));
            };
            let Ok(init_ctx) = super::super::initial_plan_context(&opts) else {
                return Err(TestCaseError::fail("failed to build initial context"));
            };
            let mut sync_calls = 0usize;
            let res = super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                &state_dir,
                &encoded,
                &init_ctx,
                || {},
                |_| Ok(()),
                |_| Ok(()),
                |anchor, dir| {
                    sync_calls += 1;
                    anchor.sync_all(dir)?;
                    if sync_calls == 1 {
                        if swap_dir {
                            fs::rename(dir, &old_path)
                                .and_then(|()| fs::rename(&other_path, dir))
                                .map_err(|err| crate::session::AppError::Io {
                                    operation: "swap prop dir after publish",
                                    detail: err.to_string(),
                                })?;
                        } else {
                            fs::remove_file(dir.join("event_log.jsonl")).map_err(|err| {
                                crate::session::AppError::Io {
                                    operation: "remove event log after publish",
                                    detail: err.to_string(),
                                }
                            })?;
                        }
                    }
                    Ok(())
                },
            );
            prop_assert!(res.is_err());
            if swap_dir {
                prop_assert_eq!(sync_calls, 1);
                prop_assert_eq!(fs::read(state_path.join("event_log.jsonl")).ok(), Some(ev_bytes));
                prop_assert_eq!(fs::read(state_path.join("contexts.jsonl")).ok(), Some(ctx_bytes));
                prop_assert_eq!(
                    fs::read(state_path.join("plan_bindings.json")).ok(),
                    Some(bind_bytes)
                );
            } else {
                prop_assert_eq!(sync_calls, 2);
                prop_assert!(!state_path.join("event_log.jsonl").exists());
                prop_assert!(!state_path.join("contexts.jsonl").exists());
                prop_assert!(!state_path.join("plan_bindings.json").exists());
            }
        }

        #[test]
        fn pinned_worktree_spawner_deducts_validation_delay_and_rejects_exhaustion(
            budget_ms in 0u64..=2_000,
            delay_ms in 0u64..=2_000,
        ) {
            use symbiote_adapter_cli::{
                CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError,
                ProcessExit, ProcessOutput, ProcessSpawner, ProgramName, SpawnedProcess,
            };

            struct PropPinnedProc;

            impl SpawnedProcess for PropPinnedProc {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new())))
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    Ok(())
                }
            }

            #[derive(Default)]
            struct PropPinnedSpy {
                observed_budget_ms: Option<u64>,
            }

            impl ProcessSpawner for PropPinnedSpy {
                type Handle = PropPinnedProc;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    Ok(PropPinnedProc)
                }

                fn spawn_with_budget(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: CliTimeoutSecs,
                    budget_ms: u64,
                ) -> Result<Self::Handle, ProcessError> {
                    self.observed_budget_ms = Some(budget_ms);
                    Ok(PropPinnedProc)
                }
            }

            struct PropSteppingClock {
                clock: std::sync::Arc<symbiote_runtime::ManualClock>,
                step_ms: u64,
                calls: std::sync::atomic::AtomicUsize,
            }

            impl symbiote_runtime::ClockPort for PropSteppingClock {
                fn now(&self) -> symbiote_runtime::MonotonicInstant {
                    let idx = self.calls.fetch_add(1, Ordering::AcqRel);
                    if idx % 2 == 1 && self.step_ms > 0 {
                        let _ = self.clock.advance_millis(self.step_ms);
                    }
                    self.clock.now()
                }

                fn now_epoch_millis(&self) -> symbiote_kernel::EpochMillis {
                    self.clock.now_epoch_millis()
                }

                fn sleep(&self, duration: core::time::Duration) {
                    self.clock.sleep(duration);
                }
            }

            let Ok(program) = ProgramName::try_new("agy".to_owned()) else {
                return Err(TestCaseError::fail("invalid ProgramName"));
            };
            let spec = CommandSpec {
                program,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            let clock = std::sync::Arc::new(symbiote_runtime::ManualClock::new());
            let mut pinned = super::super::PinnedWorktreeSpawner::new(
                PropPinnedSpy::default(),
                PropSteppingClock {
                    clock,
                    step_ms: delay_ms,
                    calls: std::sync::atomic::AtomicUsize::new(0),
                },
            );
            let limit = CliTimeoutSecs::const_new::<5>();
            let res = pinned.spawn_with_budget(&spec, limit, budget_ms);
            let remaining = budget_ms.saturating_sub(delay_ms);
            if remaining == 0 {
                let is_timeout = matches!(res, Err(ProcessError::TimedOut { .. }));
                prop_assert!(is_timeout);
                prop_assert_eq!(pinned.inner.observed_budget_ms, None);
            } else {
                prop_assert!(res.is_ok());
                prop_assert_eq!(pinned.inner.observed_budget_ms, Some(remaining));
            }
        }

        #[test]
        fn decodes_up_to_current_version_and_fails_closed_for_omitted_versioned_capacity_over_max_and_future_versions(
            raw in prop::option::of(prop_oneof![
                Just(0u64),
                1u64..=u64::from(symbiote_runtime::FormatVersion::CURRENT.as_u8()),
                Just(u64::from(symbiote_runtime::FormatVersion::CURRENT.as_u8())),
                Just(u64::from(symbiote_runtime::FormatVersion::CURRENT.as_u8()) + 1),
                (u64::from(symbiote_runtime::FormatVersion::CURRENT.as_u8()) + 1)..=100u64,
                any::<u64>(),
            ]),
            cap in prop::option::of(1usize..=96),
        ) {
            use symbiote_runtime::{FormatVersion, PersistedArtifactKind};

            let current = u64::from(FormatVersion::CURRENT.as_u8());
            let p = Path::new("plan_bindings.json");
            let check = |raw: Option<u64>, cap: Option<usize>| -> Result<(), TestCaseError> {
                let cap_fragment = cap.map_or_else(String::new, |c| format!(r#","capacity":{c}"#));
                let json = match raw {
                    None => format!(r#"{{"filter":"runnable"{cap_fragment},"bindings":[]}}"#),
                    Some(v) if v <= current => format!(
                        r#"{{"format_version":{v},"filter":"runnable"{cap_fragment},"bindings":[]}}"#
                    ),
                    Some(future) => format!(
                        r#"{{"format_version":{future},"future_only":true,"filter":"runnable"{cap_fragment},"bindings":[]}}"#
                    ),
                };
                let res = super::super::decode_plan_bindings_bytes(json.as_bytes(), p);
                match raw {
                    None | Some(0) => match cap {
                        Some(c) if c > usize::from(crate::cli::MAX_PLAN_CAPACITY) => {
                            let is_cap_err = matches!(
                                res,
                                Err(crate::session::AppError::InvalidConfig {
                                    field: "capacity",
                                    ..
                                })
                            );
                            prop_assert!(is_cap_err);
                        }
                        _ => {
                            prop_assert!(res.is_ok());
                            if let Ok(b) = res {
                                prop_assert_eq!(b.format_version, FormatVersion::LEGACY_V0);
                                prop_assert_eq!(
                                    b.run_config.capacity().as_usize(),
                                    cap.unwrap_or(1)
                                );
                            }
                        }
                    },
                    Some(v) if v <= current => match cap {
                        None => {
                            let is_cap_err = matches!(
                                res,
                                Err(crate::session::AppError::InvalidConfig {
                                    field: "capacity",
                                    ..
                                })
                            );
                            prop_assert!(is_cap_err);
                        }
                        Some(c) if c > usize::from(crate::cli::MAX_PLAN_CAPACITY) => {
                            let is_cap_err = matches!(
                                res,
                                Err(crate::session::AppError::InvalidConfig {
                                    field: "capacity",
                                    ..
                                })
                            );
                            prop_assert!(is_cap_err);
                        }
                        Some(c) => {
                            prop_assert!(res.is_ok());
                            if let Ok(b) = res {
                                prop_assert_eq!(u64::from(b.format_version.as_u8()), v);
                                if v == current {
                                    prop_assert_eq!(b.format_version, FormatVersion::CURRENT);
                                }
                                prop_assert_eq!(b.run_config.capacity().as_usize(), c);
                            }
                        }
                    },
                    Some(future) => {
                        let is_unsupported = matches!(
                            res,
                            Err(crate::session::AppError::UnsupportedFormatVersion(err))
                                if err.artifact() == PersistedArtifactKind::PlanBindings
                                    && err.found() == future
                                    && err.max_supported() == FormatVersion::CURRENT
                        );
                        prop_assert!(is_unsupported);
                    }
                }
                Ok(())
            };

            check(raw, cap)?;
            check(Some(current), cap)?;
            check(Some(current + 1), cap)?;
        }

        #[test]
        fn session_run_config_structural_match_legacy_projection_and_typed_decode_fail_closed(
            cap_a in 1u16..=crate::cli::MAX_PLAN_CAPACITY,
            cap_b in 1u16..=crate::cli::MAX_PLAN_CAPACITY,
            provider_idx in 0usize..2,
            worker_idx in 0usize..2,
            catalog_idx in 0usize..2,
            has_model in any::<bool>(),
            bad_token in "[a-z0-9_-]{3,16}".prop_filter(
                "exclude valid provider/filter names",
                |s| !matches!(s.as_str(), "agy" | "codex" | "runnable" | "all" | "pending")
            ),
        ) {
            use symbiote_adapter_cli::{CliExecutionMode, WorkingDir};
            use symbiote_adapter_llm::ModelName;
            use symbiote_kernel::CapabilityId;
            use symbiote_petri::TransitionId;
            use symbiote_plan::PlanStepKind;

            let providers = [CliProviderChoice::Agy, CliProviderChoice::Codex];
            let worker_modes = [CliExecutionMode::ReadOnly, CliExecutionMode::WorkspaceWrite];
            let catalogs = [crate::cli::CatalogMode::None, crate::cli::CatalogMode::Starter];
            let Some(cap_a) = Capacity::try_from_u16(cap_a) else {
                return Err(TestCaseError::fail("invalid cap_a"));
            };
            let Some(cap_b) = Capacity::try_from_u16(cap_b) else {
                return Err(TestCaseError::fail("invalid cap_b"));
            };
            let Ok(base_a) = WorkingDir::try_new("/tmp/sym-base-a".to_owned()) else {
                return Err(TestCaseError::fail("invalid base_a"));
            };
            let Ok(base_b) = WorkingDir::try_new("/tmp/sym-base-b".to_owned()) else {
                return Err(TestCaseError::fail("invalid base_b"));
            };
            let Ok(model_a) = ModelName::try_new("model-alpha".to_owned()) else {
                return Err(TestCaseError::fail("invalid model_a"));
            };
            let Ok(model_b) = ModelName::try_new("model-beta".to_owned()) else {
                return Err(TestCaseError::fail("invalid model_b"));
            };

            let cfg = super::super::SessionRunConfig {
                worker_mode: worker_modes[worker_idx],
                catalog: catalogs[catalog_idx],
                provider: providers[provider_idx],
                model: if has_model { Some(model_a.clone()) } else { None },
                base_dir: base_a.clone(),
                capacity: cap_a,
                task_timeout: symbiote::TaskTimeout::DEFAULT,
                pass_env: Vec::new(),
                pass_secret_env: Vec::new(),
                gate_loop: None,
            };
            prop_assert_eq!(cfg.scheduler_policy().capacity(), cap_a);
            prop_assert_eq!(cfg.verify_structural_match(&cfg), Ok(()));

            let typed = super::super::PersistedRunConfig::Typed(cfg.clone());
            prop_assert_eq!(typed.capacity(), cap_a);
            prop_assert_eq!(typed.resolve_for_resume(&cfg, PlanCapacity::Default, None, &[]), Ok(cfg.clone()));
            let explicit_res = typed.resolve_for_resume(&cfg, PlanCapacity::Explicit(cap_b), None, &[]);
            if cap_a == cap_b {
                prop_assert_eq!(explicit_res, Ok(cfg.clone()));
            } else {
                let is_cap_err = matches!(
                    explicit_res,
                    Err(crate::session::AppError::InvalidConfig { field: "capacity", .. })
                );
                prop_assert!(is_cap_err);
            }

            let mut diff_mode = cfg.clone();
            diff_mode.worker_mode = worker_modes[1 - worker_idx];
            let is_mode_err = matches!(
                cfg.verify_structural_match(&diff_mode),
                Err(crate::session::AppError::InvalidConfig { field: "worker_mode", .. })
            );
            prop_assert!(is_mode_err);

            let mut diff_cat = cfg.clone();
            diff_cat.catalog = catalogs[1 - catalog_idx];
            let is_cat_err = matches!(
                cfg.verify_structural_match(&diff_cat),
                Err(crate::session::AppError::InvalidConfig { field: "catalog", .. })
            );
            prop_assert!(is_cat_err);

            let mut diff_prov = cfg.clone();
            diff_prov.provider = providers[1 - provider_idx];
            let is_prov_err = matches!(
                cfg.verify_structural_match(&diff_prov),
                Err(crate::session::AppError::InvalidConfig { field: "provider", .. })
            );
            prop_assert!(is_prov_err);

            let mut diff_model = cfg.clone();
            diff_model.model = if has_model { Some(model_b) } else { Some(model_a.clone()) };
            let is_model_err = matches!(
                cfg.verify_structural_match(&diff_model),
                Err(crate::session::AppError::InvalidConfig { field: "model", .. })
            );
            prop_assert!(is_model_err);

            let mut diff_base = cfg.clone();
            diff_base.base_dir = base_b;
            let is_base_err = matches!(
                cfg.verify_structural_match(&diff_base),
                Err(crate::session::AppError::InvalidConfig { field: "plan_path", .. })
            );
            prop_assert!(is_base_err);

            // Legacy compatibility: omitted provider + omitted base_dir checks absolute paths.
            let abs_task = super::super::bindings::PersistedPlanBinding {
                capability_id: CapabilityId::const_new::<1001>(),
                transition_id: TransitionId::const_new::<1>(),
                kind: PlanStepKind::Task,
                task_id: Some("T-1".to_owned()),
                title: Some("Task".to_owned()),
                description: None,
                git_branch: None,
                working_dir: Some("/tmp/abs".to_owned()),
                try_number: None,
                max_tries: None,
            };
            let rel_task = super::super::bindings::PersistedPlanBinding {
                working_dir: Some("relative".to_owned()),
                ..abs_task.clone()
            };
            let legacy_omitted = super::super::PersistedRunConfig::Legacy(
                super::super::bindings::LegacySessionRunConfig {
                    worker_mode: cfg.worker_mode,
                    catalog: cfg.catalog,
                    provider: None,
                    model: None,
                    base_dir: None,
                    capacity: cap_a,
                    task_timeout: symbiote::TaskTimeout::DEFAULT,
                    pass_env: Vec::new(),
                    pass_secret_env: Vec::new(),
                },
            );
            prop_assert_eq!(
                legacy_omitted.resolve_for_resume(&cfg, PlanCapacity::Default, None, &[abs_task]),
                Ok(cfg.clone())
            );
            let is_rel_err = matches!(
                legacy_omitted.resolve_for_resume(&cfg, PlanCapacity::Default, None, &[rel_task]),
                Err(crate::session::AppError::InvalidConfig { field: "plan_path", .. })
            );
            prop_assert!(is_rel_err);

            let legacy_with_base = super::super::PersistedRunConfig::Legacy(
                super::super::bindings::LegacySessionRunConfig {
                    worker_mode: cfg.worker_mode,
                    catalog: cfg.catalog,
                    provider: None,
                    model: Some(model_a),
                    base_dir: Some(base_a),
                    capacity: cap_a,
                    task_timeout: symbiote::TaskTimeout::DEFAULT,
                    pass_env: Vec::new(),
                    pass_secret_env: Vec::new(),
                },
            );
            let with_base_res = legacy_with_base.resolve_for_resume(&cfg, PlanCapacity::Default, None, &[]);
            if has_model {
                prop_assert_eq!(with_base_res, Ok(cfg));
            } else {
                let is_legacy_model_err = matches!(
                    with_base_res,
                    Err(crate::session::AppError::InvalidConfig { field: "model", .. })
                );
                prop_assert!(is_legacy_model_err);
            }

            // Invalid typed fields reject cleanly at decode time.
            let p = Path::new("plan_bindings.json");
            let bad_provider = format!(
                r#"{{"format_version":2,"filter":"runnable","provider":"{bad_token}","base_dir":"/tmp","capacity":2,"bindings":[]}}"#
            );
            prop_assert!(super::super::decode_plan_bindings_bytes(bad_provider.as_bytes(), p).is_err());
            let bad_filter = format!(
                r#"{{"format_version":2,"filter":"{bad_token}","provider":"agy","base_dir":"/tmp","capacity":2,"bindings":[]}}"#
            );
            prop_assert!(super::super::decode_plan_bindings_bytes(bad_filter.as_bytes(), p).is_err());
            let bad_model = r#"{"format_version":2,"filter":"runnable","provider":"agy","model":"has space","base_dir":"/tmp","capacity":2,"bindings":[]}"#;
            prop_assert!(super::super::decode_plan_bindings_bytes(bad_model.as_bytes(), p).is_err());
            let bad_base = r#"{"format_version":2,"filter":"runnable","provider":"agy","base_dir":"","capacity":2,"bindings":[]}"#;
            prop_assert!(super::super::decode_plan_bindings_bytes(bad_base.as_bytes(), p).is_err());
        }

        #[test]
        fn shared_validated_resume_state_agrees_with_status_across_context_damage_modes(
            damage_mode in 0u8..4,
        ) {
            use symbiote_runtime::CONTEXT_LOG_FILE_NAME;

            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let plan_file = tmp.0.join("seq.yaml");
            prop_assert!(
                fs::write(
                    &plan_file,
                    "tasks:\n- id: T-1\n  title: A\n  status: pending\n- id: T-2\n  title: B\n  status: pending\n  depends_on:\n  - T-1\n",
                )
                .is_ok()
            );
            let Some(plan_raw) = plan_file.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 plan path"));
            };
            let Ok(plan_path) = PlanPath::try_new(plan_raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let state_path = tmp.0.join("state");
            let Some(state_raw) = state_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 state path"));
            };
            let Ok(state_dir) = crate::cli::StateDirPath::try_new(state_raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid StateDirPath"));
            };
            let fresh = RunPlanOptions {
                plan_path,
                provider: CliProviderChoice::Agy,
                worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                model: None,
                capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
                filter: PlanFilterMode::Runnable,
                catalog: crate::cli::CatalogMode::None,
                state_dir: Some(state_dir.clone()),
                resume: ResumeMode::Fresh,
                execution_mode: ExecutionMode::Execute,
                max_ticks: MaxTicks::const_new::<4>(),
                poll_ms: PollIntervalMs::const_new::<1>(),
                max_blocked_polls: MaxBlockedPolls::const_new::<32>(),
                task_timeout: None,
                liveness_timeout_secs: None,
                build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                gate_config: None,
                format: OutputFormat::Json,
            };
            let mut r1 = FakeProcessRunner::new();
            r1.push_stdout(
                serde_json::json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": ["ok-1"] }
                })
                .to_string(),
            );
            let first = execute_plan_with_spawner(
                &fresh,
                crate::SyncRunnerSpawner(&mut r1),
                |_| {},
                |_| {},
            );
            let is_resumable = matches!(
                first,
                Err(crate::session::AppError::TickBudgetExceeded {
                    resumability: crate::session::BudgetStopResumability::Resumable,
                    ..
                })
            );
            prop_assert!(is_resumable, "unexpected first outcome: {first:?}");

            let ctx_path = state_path.join(CONTEXT_LOG_FILE_NAME);
            let Ok(orig_ctx) = fs::read_to_string(&ctx_path) else {
                return Err(TestCaseError::fail("failed to read contexts.jsonl"));
            };
            match damage_mode {
                0 => prop_assert!(fs::remove_file(&ctx_path).is_ok()),
                1 => prop_assert!(fs::write(&ctx_path, "").is_ok()),
                2 => {
                    let wrote = fs::write(&ctx_path, "not-json\n").is_ok();
                    prop_assert!(wrote);
                }
                _ => {
                    let mut lines: Vec<String> = orig_ctx.lines().map(ToOwned::to_owned).collect();
                    let Some(last) = lines.last_mut() else {
                        return Err(TestCaseError::fail("empty contexts.jsonl"));
                    };
                    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(last) else {
                        return Err(TestCaseError::fail("invalid context JSON line"));
                    };
                    val["context"] = serde_json::json!(["non-monotonic"]);
                    let Ok(rewritten) = serde_json::to_string(&val) else {
                        return Err(TestCaseError::fail("failed to serialize context line"));
                    };
                    *last = rewritten;
                    let body = format!("{}\n", lines.join("\n"));
                    let wrote = fs::write(&ctx_path, body).is_ok();
                    prop_assert!(wrote);
                }
            }

            let Ok(validated) = super::super::load_validated_resume_state_readonly(&state_dir)
            else {
                return Err(TestCaseError::fail("shared pre-validation unexpectedly errored"));
            };
            prop_assert_eq!(
                validated.context_status(),
                crate::status::ContextRecoveryStatus::Unavailable
            );
            prop_assert!(
                validated.require_intact_session(super::super::SessionMutationAction::Resume).is_err()
            );

            let Ok(status) = crate::status::inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("status unexpectedly errored"));
            };
            prop_assert_eq!(status.disposition, crate::status::StatusDisposition::Corrupt);

            let resume_opts = RunPlanOptions {
                resume: ResumeMode::Resume,
                max_ticks: MaxTicks::const_new::<32>(),
                ..fresh
            };
            let mut resume_runner = FakeProcessRunner::new();
            let resumed = execute_plan_with_spawner(
                &resume_opts,
                crate::SyncRunnerSpawner(&mut resume_runner),
                |_| {},
                |_| {},
            );
            prop_assert!(resumed.is_err());
        }

        #[test]
        fn budget_drain_covers_healthy_resumable_completion_hung_cancel_and_stranded_branches(
            branch in 0u8..4,
            poll_delay in 1usize..=2,
            cap_raw in 2usize..=4,
        ) {
            use std::sync::Arc;
            use std::sync::atomic::AtomicUsize;

            use symbiote_adapter_cli::{
                CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner,
                SpawnedProcess,
            };

            struct ScriptedDrainHandle {
                remaining_polls: usize,
                hang_forever: bool,
                kills: Arc<AtomicUsize>,
                output: Option<ProcessOutput>,
            }

            impl SpawnedProcess for ScriptedDrainHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    if self.hang_forever {
                        return Ok(None);
                    }
                    if self.remaining_polls > 0 {
                        self.remaining_polls -= 1;
                        return Ok(None);
                    }
                    Ok(self.output.take())
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    let _ = self.kills.fetch_add(1, Ordering::AcqRel);
                    self.output = None;
                    Ok(())
                }
            }

            struct ScriptedDrainSpawner {
                poll_delay: usize,
                hang_forever: bool,
                spawns: Arc<AtomicUsize>,
                kills: Arc<AtomicUsize>,
            }

            impl ProcessSpawner for ScriptedDrainSpawner {
                type Handle = ScriptedDrainHandle;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    let n = self.spawns.fetch_add(1, Ordering::AcqRel) + 1;
                    let stdout = serde_json::json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": [format!("ok-{n}")] }
                    })
                    .to_string();
                    Ok(ScriptedDrainHandle {
                        remaining_polls: self.poll_delay,
                        hang_forever: self.hang_forever,
                        kills: Arc::clone(&self.kills),
                        output: Some(ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new())),
                    })
                }
            }

            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            let state_path = tmp.0.join("state");
            let Some(state_raw) = state_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 state path"));
            };
            let Ok(state_dir) = crate::cli::StateDirPath::try_new(state_raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid StateDirPath"));
            };
            let Some(cap) = Capacity::try_from_usize(cap_raw) else {
                return Err(TestCaseError::fail("invalid Capacity"));
            };

            match branch {
                // 0: Healthy drain at budget stop -> rc=3 (Resumable), plain --resume completes rc=0.
                0 => {
                    let yaml = "tasks:\n- id: T-1\n  title: A\n  status: pending\n- id: T-2\n  title: B\n  status: pending\n- id: T-3\n  title: C\n  status: pending\n  depends_on:\n  - T-1\n  - T-2\n";
                    let file_path = tmp.0.join("healthy.yaml");
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    let Some(plan_raw) = file_path.to_str() else {
                        return Err(TestCaseError::fail("non-UTF-8 plan path"));
                    };
                    let Ok(plan_path) = PlanPath::try_new(plan_raw.to_owned()) else {
                        return Err(TestCaseError::fail("invalid PlanPath"));
                    };
                    let spawns = Arc::new(AtomicUsize::new(0));
                    let kills = Arc::new(AtomicUsize::new(0));
                    let part1 = RunPlanOptions {
                        plan_path,
                        provider: CliProviderChoice::Agy,
                        worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                        model: None,
                        capacity: PlanCapacity::Explicit(cap),
                        filter: PlanFilterMode::Runnable,
                        catalog: crate::cli::CatalogMode::None,
                        state_dir: Some(state_dir.clone()),
                        resume: ResumeMode::Fresh,
                        execution_mode: ExecutionMode::Execute,
                        max_ticks: MaxTicks::const_new::<7>(),
                        poll_ms: PollIntervalMs::const_new::<1>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<32>(),
                        task_timeout: None,
                        liveness_timeout_secs: None,
                        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                        gate_config: None,
                        format: OutputFormat::Json,
                    };
                    let r1 = execute_plan_with_spawner(
                        &part1,
                        ScriptedDrainSpawner {
                            poll_delay,
                            hang_forever: false,
                            spawns: Arc::clone(&spawns),
                            kills: Arc::clone(&kills),
                        },
                        |_| {},
                        |_| {},
                    );
                    let is_resumable = matches!(
                        r1,
                        Err(crate::session::AppError::TickBudgetExceeded {
                            resumability: crate::session::BudgetStopResumability::Resumable,
                            ..
                        })
                    );
                    prop_assert!(is_resumable);
                    prop_assert_eq!(kills.load(Ordering::Acquire), 0);
                    let resume_opts = RunPlanOptions {
                        resume: ResumeMode::Resume,
                        capacity: PlanCapacity::Default,
                        max_ticks: MaxTicks::const_new::<64>(),
                        ..part1
                    };
                    let r2 = execute_plan_with_spawner(
                        &resume_opts,
                        ScriptedDrainSpawner {
                            poll_delay: 0,
                            hang_forever: false,
                            spawns: Arc::clone(&spawns),
                            kills,
                        },
                        |_| {},
                        |_| {},
                    );
                    let is_done = matches!(
                        r2,
                        Ok(PlanExecutionOutput::Executed(ref s)) if s.capacity == cap
                    );
                    prop_assert!(is_done);
                    prop_assert_eq!(spawns.load(Ordering::Acquire), 3);
                }
                // 1: Hung worker hits quiesce blocked-poll limit -> cancels worker and returns rc=4 (JobsInDoubt).
                1 => {
                    let yaml = "tasks:\n- id: T-1\n  title: Hung\n  status: pending\n";
                    let file_path = tmp.0.join("hung.yaml");
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    let Some(plan_raw) = file_path.to_str() else {
                        return Err(TestCaseError::fail("non-UTF-8 plan path"));
                    };
                    let Ok(plan_path) = PlanPath::try_new(plan_raw.to_owned()) else {
                        return Err(TestCaseError::fail("invalid PlanPath"));
                    };
                    let spawns = Arc::new(AtomicUsize::new(0));
                    let kills = Arc::new(AtomicUsize::new(0));
                    let opts = RunPlanOptions {
                        plan_path,
                        provider: CliProviderChoice::Agy,
                        worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                        model: None,
                        capacity: PlanCapacity::Explicit(cap),
                        filter: PlanFilterMode::Runnable,
                        catalog: crate::cli::CatalogMode::None,
                        state_dir: Some(state_dir),
                        resume: ResumeMode::Fresh,
                        execution_mode: ExecutionMode::Execute,
                        max_ticks: MaxTicks::const_new::<2>(),
                        poll_ms: PollIntervalMs::const_new::<1>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<3>(),
                        task_timeout: None,
                        liveness_timeout_secs: None,
                        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                        gate_config: None,
                        format: OutputFormat::Json,
                    };
                    let res = execute_plan_with_spawner(
                        &opts,
                        ScriptedDrainSpawner {
                            poll_delay,
                            hang_forever: true,
                            spawns,
                            kills: Arc::clone(&kills),
                        },
                        |_| {},
                        |_| {},
                    );
                    let is_in_doubt = matches!(
                        res,
                        Err(crate::session::AppError::JobsInDoubt(ref jobs)) if !jobs.is_empty()
                    );
                    prop_assert!(is_in_doubt);
                    prop_assert!(kills.load(Ordering::Acquire) >= 1);
                }
                // 2: Single task finishes during drain -> returns Completed (rc=0), never rc=3.
                2 => {
                    let yaml = "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n";
                    let file_path = tmp.0.join("complete-drain.yaml");
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    let Some(plan_raw) = file_path.to_str() else {
                        return Err(TestCaseError::fail("non-UTF-8 plan path"));
                    };
                    let Ok(plan_path) = PlanPath::try_new(plan_raw.to_owned()) else {
                        return Err(TestCaseError::fail("invalid PlanPath"));
                    };
                    let opts = RunPlanOptions {
                        plan_path,
                        provider: CliProviderChoice::Agy,
                        worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                        model: None,
                        capacity: PlanCapacity::Explicit(cap),
                        filter: PlanFilterMode::Runnable,
                        catalog: crate::cli::CatalogMode::None,
                        state_dir: Some(state_dir),
                        resume: ResumeMode::Fresh,
                        execution_mode: ExecutionMode::Execute,
                        max_ticks: MaxTicks::const_new::<2>(),
                        poll_ms: PollIntervalMs::const_new::<1>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<32>(),
                        task_timeout: None,
                        liveness_timeout_secs: None,
                        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                        gate_config: None,
                        format: OutputFormat::Json,
                    };
                    let res = execute_plan_with_spawner(
                        &opts,
                        ScriptedDrainSpawner {
                            poll_delay,
                            hang_forever: false,
                            spawns: Arc::new(AtomicUsize::new(0)),
                            kills: Arc::new(AtomicUsize::new(0)),
                        },
                        |_| {},
                        |_| {},
                    );
                    prop_assert!(matches!(res, Ok(PlanExecutionOutput::Executed(_))));
                }
                // 3: Stranded external InDoubt job with spare capacity rejects rc=3 and returns rc=4 on resume.
                _ => {
                    let yaml = "tasks:\n- id: T-1\n  title: A\n  status: pending\n- id: T-2\n  title: B\n  status: pending\n- id: T-3\n  title: C\n  status: pending\n";
                    let file_path = tmp.0.join("stranded.yaml");
                    prop_assert!(fs::write(&file_path, yaml).is_ok());
                    let Some(plan_raw) = file_path.to_str() else {
                        return Err(TestCaseError::fail("non-UTF-8 plan path"));
                    };
                    let Ok(plan_path) = PlanPath::try_new(plan_raw.to_owned()) else {
                        return Err(TestCaseError::fail("invalid PlanPath"));
                    };
                    let cap3 = Capacity::try_from_usize(cap_raw.max(3)).unwrap_or(Capacity::const_new::<3>());
                    let fresh = RunPlanOptions {
                        plan_path,
                        provider: CliProviderChoice::Agy,
                        worker_mode: symbiote_adapter_cli::CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
                        model: None,
                        capacity: PlanCapacity::Explicit(cap3),
                        filter: PlanFilterMode::Runnable,
                        catalog: crate::cli::CatalogMode::None,
                        state_dir: Some(state_dir.clone()),
                        resume: ResumeMode::Fresh,
                        execution_mode: ExecutionMode::Execute,
                        max_ticks: MaxTicks::const_new::<8>(),
                        poll_ms: PollIntervalMs::const_new::<1>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<2>(),
                        task_timeout: None,
                        liveness_timeout_secs: None,
                        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                        gate_config: None,
                        format: OutputFormat::Json,
                    };
                    // Tick 8 submits Job 2 (hung) while Jobs 3 & 4 stay Created; hung quiesce marks Job 2 InDoubt / halts rc=4.
                    let first = execute_plan_with_spawner(
                        &fresh,
                        ScriptedDrainSpawner {
                            poll_delay,
                            hang_forever: true,
                            spawns: Arc::new(AtomicUsize::new(0)),
                            kills: Arc::new(AtomicUsize::new(0)),
                        },
                        |_| {},
                        |_| {},
                    );
                    prop_assert!(matches!(first, Err(crate::session::AppError::JobsInDoubt(_))));
                    // Plain --resume with max_ticks=1 executes one tick while Job 2 remains unowned external InDoubt;
                    // budget stop must return JobsInDoubt (rc=4), NEVER Resumable (rc=3).
                    let resume_opts = RunPlanOptions {
                        resume: ResumeMode::Resume,
                        capacity: PlanCapacity::Default,
                        max_ticks: MaxTicks::const_new::<1>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<16>(),
                        ..fresh
                    };
                    let resumed = execute_plan_with_spawner(
                        &resume_opts,
                        ScriptedDrainSpawner {
                            poll_delay: 0,
                            hang_forever: false,
                            spawns: Arc::new(AtomicUsize::new(0)),
                            kills: Arc::new(AtomicUsize::new(0)),
                        },
                        |_| {},
                        |_| {},
                    );
                    let is_stranded = matches!(
                        resumed,
                        Err(crate::session::AppError::JobsInDoubt(ref jobs)) if !jobs.is_empty()
                    );
                    prop_assert!(is_stranded);
                }
            }
        }
    }
}

mod validate_concurrent_write_workdirs {
    use symbiote_adapter_cli::CliExecutionMode;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn matches_exact_dag_order_and_mode_capacity_oracle(
            n in 2usize..=5,
            edge_mask in 0u16..1024,
            dir_choices in prop::collection::vec(0usize..3, 5),
            reverse_order in any::<bool>(),
            writable in any::<bool>(),
            cap in 1usize..=4,
        ) {
            let Ok(tmp) = PropPlanDir::new() else {
                return Err(TestCaseError::fail("failed to create PropPlanDir"));
            };
            // Build a random acyclic DAG on 0..n (edges only from smaller to larger index).
            let mut adj = vec![vec![false; n]; n];
            let mut bit = 0usize;
            for (i, row) in adj.iter_mut().enumerate() {
                for cell in row.iter_mut().skip(i + 1) {
                    if ((edge_mask >> (bit % 10)) & 1) == 1 {
                        *cell = true;
                    }
                    bit += 1;
                }
            }
            // Floyd-Warshall transitive closure as independent oracle.
            let mut reach = adj.clone();
            for k in 0..n {
                for i in 0..n {
                    for j in 0..n {
                        if reach[i][k] && reach[k][j] {
                            reach[i][j] = true;
                        }
                    }
                }
            }
            let dirs = ["wt-0", "wt-1", "wt-2"];
            for d in dirs {
                prop_assert!(fs::create_dir(tmp.0.join(d)).is_ok());
            }
            let mut yaml = String::from("tasks:\n");
            let order: Vec<usize> = if reverse_order {
                (0..n).rev().collect()
            } else {
                (0..n).collect()
            };
            for &i in &order {
                let dir_idx = dir_choices[i];
                let _ = writeln!(yaml, "- id: T-{i}\n  title: Task {i}\n  status: pending");
                if dir_idx < 2 {
                    let _ = writeln!(yaml, "  git_worktree_path: {}", dirs[dir_idx]);
                }
                let deps: Vec<usize> = (0..i).filter(|&u| adj[u][i]).collect();
                if !deps.is_empty() {
                    yaml.push_str("  depends_on:\n");
                    for u in deps {
                        let _ = writeln!(yaml, "  - T-{u}");
                    }
                }
            }
            let file_path = tmp.0.join("dag.yaml");
            prop_assert!(fs::write(&file_path, yaml).is_ok());
            let Some(raw) = file_path.to_str() else {
                return Err(TestCaseError::fail("non-UTF-8 path"));
            };
            let Ok(plan_path) = PlanPath::try_new(raw.to_owned()) else {
                return Err(TestCaseError::fail("invalid PlanPath"));
            };
            let Ok(compiled) = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable) else {
                return Err(TestCaseError::fail("failed to compile plan"));
            };
            let Ok((_, steps)) = build_plan_router(&plan_path, &compiled, ExecutionMode::Execute)
            else {
                return Err(TestCaseError::fail("failed to build plan router"));
            };
            let Some(capacity) = Capacity::try_from_usize(cap) else {
                return Err(TestCaseError::fail("invalid Capacity"));
            };
            let worker_mode = if writable {
                CliExecutionMode::WorkspaceWrite
            } else {
                CliExecutionMode::ReadOnly
            };
            let mut expected_conflict = false;
            if writable && cap > 1 {
                for i in 0..n {
                    for j in (i + 1)..n {
                        if dir_choices[i] == dir_choices[j] && !reach[i][j] && !reach[j][i] {
                            expected_conflict = true;
                        }
                    }
                }
            }
            let res = validate_concurrent_write_workdirs(steps.as_slice(), worker_mode, capacity);
            if expected_conflict {
                let is_workdir_err = matches!(
                    res,
                    Err(crate::session::AppError::InvalidConfig { field: "working_dir", .. })
                );
                prop_assert!(is_workdir_err);
            } else {
                prop_assert!(res.is_ok());
            }
        }
    }
}

mod format_worker_telemetry_ndjson {
    use super::*;
    use symbiote_adapter_cli::WorkerProgressTelemetry;
    use symbiote_adapter_llm::{CostMicros, TokenCount, TokenUsage};
    use symbiote_runtime::{CoordinatorSteeringState, SteeringGuidance};

    proptest! {
        #[test]
        fn always_emits_single_line_v1_json_preserving_fields(
            job_raw in 1u64..10_000,
            elapsed_ms in 0u64..1_000_000,
            bytes_observed in 0u64..1_000_000,
            input_tokens in 0u64..100_000,
            output_tokens in 0u64..100_000,
            cost_raw in 0u64..1_000_000,
            with_accounting in any::<bool>(),
            paused in any::<bool>(),
            pending_count in 0usize..64,
            guidance_slug in "[a-zA-Z0-9 _-]{1,32}",
        ) {
            if let Some(job_id) = symbiote_kernel::JobId::try_from_u64(job_raw) {
                let base = crate::WorkerTelemetryEvent::from_worker_progress(
                    WorkerProgressTelemetry { job_id, elapsed_ms, bytes_observed, idle_ms: 0 },
                );
                let event = if with_accounting {
                    let usage = TokenUsage::try_new(
                        TokenCount::saturating_from_u64(input_tokens),
                        TokenCount::const_new::<0>(),
                        TokenCount::saturating_from_u64(output_tokens),
                        TokenCount::const_new::<0>(),
                    )
                    .ok();
                    let cost = Some(CostMicros::saturating_from_u64(cost_raw));
                    base.with_accounting(usage, cost)
                } else {
                    base
                };
                let line = crate::format_worker_telemetry_ndjson(&event);
                prop_assert!(!line.contains('\n'));
                let parsed: Option<serde_json::Value> = serde_json::from_str(&line).ok();
                prop_assert!(parsed.is_some());
                if let Some(val) = parsed {
                    prop_assert_eq!(val["format_version"].as_u64(), Some(1));
                    prop_assert_eq!(val["event"].as_str(), Some("worker_telemetry"));
                    prop_assert_eq!(val["job_id"].as_u64(), Some(job_raw));
                    prop_assert_eq!(val["elapsed_ms"].as_u64(), Some(elapsed_ms));
                    prop_assert_eq!(val["bytes_observed"].as_u64(), Some(bytes_observed));
                    prop_assert_eq!(val["token_usage"].is_object(), with_accounting);
                }

                let state = if paused {
                    CoordinatorSteeringState::Paused
                } else {
                    CoordinatorSteeringState::Running
                };
                let guidance = SteeringGuidance::try_new(guidance_slug).ok();
                let steer_line =
                    crate::format_steering_applied_ndjson(state, pending_count, guidance.as_ref());
                prop_assert!(!steer_line.contains('\n'));
                let steer_val: Option<serde_json::Value> = serde_json::from_str(&steer_line).ok();
                prop_assert!(steer_val.is_some());
                if let Some(val) = steer_val {
                    prop_assert_eq!(val["format_version"].as_u64(), Some(1));
                    prop_assert_eq!(val["event"].as_str(), Some("steering_applied"));
                    prop_assert_eq!(val["steering_state"].as_str(), Some(state.as_str()));
                    prop_assert_eq!(val["pending_guidance_count"].as_u64(), Some(pending_count as u64));
                }
            }
        }
    }
}

mod compiled_step_summary {
    use core::str::FromStr;

    use proptest::prelude::*;
    use symbiote_adapter_cli::WorkingDir;
    use symbiote_kernel::CapabilityId;
    use symbiote_petri::TransitionId;
    use symbiote_plan::{
        BoundTask, CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID, JoinedLeaves,
        LAST_TASK_CAPABILITY_ID, PlanStepKind, PlanTask, TaskBranch, TaskId, TaskStatus, TaskTitle,
    };

    use super::super::CompiledStepSummary;

    fn build_step(
        variant: u8,
        tr_raw: u16,
        cap_raw: u16,
        status_idx: usize,
        has_branch: bool,
    ) -> Option<CompiledStepSummary> {
        let tr = TransitionId::try_from_u16(tr_raw)?;
        match variant % 3 {
            0 => Some(CompiledStepSummary::PlanFork { transition_id: tr }),
            1 => {
                let cap = CapabilityId::try_from_u16(cap_raw)?;
                let tid = TaskId::from_str("T-TASK").ok()?;
                let dep = TaskId::from_str("T-DEP").ok()?;
                let title = TaskTitle::from_str("Task Title").ok()?;
                let status = TaskStatus::members()[status_idx % TaskStatus::members().len()];
                let mut plan_task = PlanTask::new(tid, title, status).with_depends_on(vec![dep]);
                if has_branch {
                    let branch = TaskBranch::from_str("dkubb/change/prop").ok()?;
                    plan_task = plan_task.with_git_branch(branch);
                }
                let bound = BoundTask::try_from_plan_task(cap, &plan_task).ok()?;
                let wd = WorkingDir::try_new("/workspace/prop".to_owned()).ok()?;
                Some(CompiledStepSummary::Task { transition_id: tr, task: bound, working_dir: wd })
            }
            _ => {
                let l1 = TaskId::from_str("T-A").ok()?;
                let l2 = TaskId::from_str("T-B").ok()?;
                let leaves = JoinedLeaves::try_new(vec![l1, l2]).ok()?;
                Some(CompiledStepSummary::PlanJoin { transition_id: tr, leaves })
            }
        }
    }

    mod capability_id {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_step_variant_and_bound_task_capability(
                variant in 0u8..3,
                tr_raw in 1u16..=1024,
                cap_raw in FIRST_TASK_CAPABILITY_ID..=LAST_TASK_CAPABILITY_ID,
            ) {
                if let Some(step) = build_step(variant, tr_raw, cap_raw, 0, false) {
                    let expected = match variant % 3 {
                        0 => Some(CAP_PLAN_FORK),
                        1 => CapabilityId::try_from_u16(cap_raw),
                        _ => Some(CAP_PLAN_JOIN),
                    };
                    prop_assert_eq!(Some(step.capability_id()), expected);
                }
            }
        }
    }

    mod transition_id {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_transition_id_for_every_variant(
                variant in 0u8..3,
                tr_raw in 1u16..=1024,
            ) {
                if let Some(step) = build_step(variant, tr_raw, FIRST_TASK_CAPABILITY_ID, 0, false) {
                    prop_assert_eq!(step.transition_id().as_u16(), tr_raw);
                }
            }
        }
    }

    mod kind {
        use super::*;

        proptest! {
            #[test]
            fn matches_variant_step_kind(variant in 0u8..3, tr_raw in 1u16..=64) {
                if let Some(step) = build_step(variant, tr_raw, FIRST_TASK_CAPABILITY_ID, 0, false) {
                    let expected = match variant % 3 {
                        0 => PlanStepKind::PlanFork,
                        1 => PlanStepKind::Task,
                        _ => PlanStepKind::PlanJoin,
                    };
                    prop_assert_eq!(step.kind(), expected);
                }
            }
        }
    }

    mod task {
        use super::*;

        proptest! {
            #[test]
            fn present_iff_variant_is_task(
                variant in 0u8..3,
                cap_raw in FIRST_TASK_CAPABILITY_ID..=LAST_TASK_CAPABILITY_ID,
            ) {
                if let Some(step) = build_step(variant, 1, cap_raw, 0, false) {
                    prop_assert_eq!(step.task().is_some(), variant % 3 == 1);
                }
            }
        }
    }

    mod joined_leaves {
        use super::*;

        proptest! {
            #[test]
            fn present_iff_variant_is_plan_join(variant in 0u8..3, tr_raw in 1u16..=64) {
                if let Some(step) = build_step(variant, tr_raw, FIRST_TASK_CAPABILITY_ID, 0, false) {
                    prop_assert_eq!(step.joined_leaves().is_some(), variant % 3 == 2);
                }
            }
        }
    }

    mod task_id {
        use super::*;

        proptest! {
            #[test]
            fn matches_bound_task_id_iff_task(variant in 0u8..3, tr_raw in 1u16..=64) {
                if let Some(step) = build_step(variant, tr_raw, FIRST_TASK_CAPABILITY_ID, 0, false) {
                    prop_assert_eq!(
                        step.task_id().map(TaskId::as_str),
                        (variant % 3 == 1).then_some("T-TASK")
                    );
                }
            }
        }
    }

    mod title {
        use super::*;

        proptest! {
            #[test]
            fn matches_bound_task_title_iff_task(variant in 0u8..3, tr_raw in 1u16..=64) {
                if let Some(step) = build_step(variant, tr_raw, FIRST_TASK_CAPABILITY_ID, 0, false) {
                    prop_assert_eq!(
                        step.title().map(TaskTitle::as_str),
                        (variant % 3 == 1).then_some("Task Title")
                    );
                }
            }
        }
    }

    mod status {
        use super::*;

        proptest! {
            #[test]
            fn matches_bound_task_status_iff_task(
                variant in 0u8..3,
                status_idx in 0usize..TaskStatus::members().len(),
            ) {
                if let Some(step) =
                    build_step(variant, 1, FIRST_TASK_CAPABILITY_ID, status_idx, false)
                {
                    let expected = (variant % 3 == 1).then(|| TaskStatus::members()[status_idx]);
                    prop_assert_eq!(step.status(), expected);
                }
            }
        }
    }

    mod depends_on {
        use super::*;

        proptest! {
            #[test]
            fn reflects_variant_prerequisite_slice(variant in 0u8..3, tr_raw in 1u16..=64) {
                if let Some(step) = build_step(variant, tr_raw, FIRST_TASK_CAPABILITY_ID, 0, false) {
                    let expected_len = match variant % 3 {
                        0 => 0,
                        1 => 1,
                        _ => 2,
                    };
                    prop_assert_eq!(step.depends_on().len(), expected_len);
                }
            }
        }
    }

    mod git_branch {
        use super::*;

        proptest! {
            #[test]
            fn returns_branch_iff_task_with_branch(variant in 0u8..3, has_branch in any::<bool>()) {
                if let Some(step) =
                    build_step(variant, 1, FIRST_TASK_CAPABILITY_ID, 0, has_branch)
                {
                    let expected = (variant % 3 == 1 && has_branch).then_some("dkubb/change/prop");
                    prop_assert_eq!(step.git_branch().map(TaskBranch::as_str), expected);
                }
            }
        }
    }

    mod working_dir {
        use super::*;

        proptest! {
            #[test]
            fn returns_working_dir_iff_task(variant in 0u8..3, tr_raw in 1u16..=64) {
                if let Some(step) = build_step(variant, tr_raw, FIRST_TASK_CAPABILITY_ID, 0, false) {
                    prop_assert_eq!(
                        step.working_dir().map(WorkingDir::as_str),
                        (variant % 3 == 1).then_some("/workspace/prop")
                    );
                }
            }
        }
    }
}

mod complete_a3_leaves {
    use core::str::FromStr as _;
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};

    use symbiote_adapter_cli::{
        ChildEnvPolicy, CliExecutionMode, CliFailureClass, CliFailureDiagnostic, CliTimeoutSecs,
        CommandArgs, CommandSpec, CommandStdin, ContainmentTier, ExitCode, ProcessError,
        ProcessExit, ProcessFailure, ProcessOutput, ProcessSpawner, ProgramName,
        SharedBuildCacheMode, SpawnedProcess, TaskRouteKey, WorkingDir,
    };
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{EventId, EventLog, Proposal};
    use symbiote_kernel::{
        ArtifactDigest, CapabilityId, CompositeEntryRejectionReason, ExecutionState, Fact,
        FailureKind, JobId, KernelToken, ROOT_SCOPE_ID, RevisionId, ScopeInstanceId, SessionId,
        SpliceRejectionReason,
    };
    use symbiote_petri::{GuardTag, PortKind, TransitionId};
    use symbiote_plan::{
        BoundGate, BoundGatePass, BoundTask, CompileMode, MaxTaskTries, PlanStepKind, PlanTask,
        TaskAttempt, TaskBranch, TaskDescription, TaskId, TaskStatus, TaskTitle, TaskTryNumber,
        TaskWorktreePath,
    };
    use symbiote_runtime::{
        ClockPort, EventLogSnapshot, MonotonicInstant, ReportDropCause, SessionPersistence,
        StoreError, StoreIoErrorKind, StoreIoOp,
    };
    use symbiote_scheduler::Capacity;

    use super::*;
    use crate::cli::{
        CatalogMode, CliProviderChoice, ExecutionMode, PlanCapacity, PlanFilterMode, PlanPath,
        StateDirPath,
    };
    use crate::plan_runner::gates::{GateCliConfig, GateCommandLine, GateSpecSource};
    use crate::plan_runner::ndjson::{
        format_completed_ndjson, format_halted_ndjson, format_in_doubt_halted_ndjson,
        format_interrupted_ndjson, format_process_containment_ndjson, format_report_dropped_ndjson,
        format_report_refused_ndjson, format_session_recovered_ndjson,
    };
    use crate::plan_runner::resume::{
        LoadedContextLog, LockedOpenError, build_validated_resume_state,
        reject_parent_traversal_through_missing_dir, replay_with_context_fallback,
        restore_rejected_ids, started_session_and_workflow, validate_initial_context_for_store,
        validate_resume_event_snapshot, verify_resumed_plan, verify_snapshot_contexts_present,
    };
    use crate::plan_runner::routing::{
        PinnedWorktreeSpawner, build_plan_router_with_gates, checked_prompt_text,
        fallback_plan_working_dir_with, insert_plan_route, path_to_utf8_str,
        render_task_instructions, resolve_task_working_dir_with, shortest_pinned_limit,
        validated_working_dir, verify_pinned_working_dir_with,
    };
    use crate::plan_runner::types::{
        BoundedList, BoundedListError, CompiledStepList, CompiledStepSummary, InDoubtJobList,
        InDoubtJobSummary, MAX_COMPILED_STEPS, SyntheticStepPresence,
        load_and_compile_plan_with_mode,
    };
    use crate::session::{AppError, BudgetStopResumability, HaltKind};

    struct SteppingClock {
        now_ms: AtomicU64,
        step_ms: u64,
    }

    impl SteppingClock {
        fn new(step_ms: u64) -> Self {
            Self { now_ms: AtomicU64::new(1_000), step_ms }
        }
    }

    impl ClockPort for SteppingClock {
        fn now(&self) -> MonotonicInstant {
            let v = self.now_ms.fetch_add(self.step_ms, Ordering::Relaxed);
            MonotonicInstant::from_millis(v)
        }

        fn sleep(&self, _duration: core::time::Duration) {}
    }

    struct DummyHandle;

    impl SpawnedProcess for DummyHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    struct ConfigurableRoutingSpawner {
        ceiling: Option<CliTimeoutSecs>,
    }

    impl ProcessSpawner for ConfigurableRoutingSpawner {
        type Handle = DummyHandle;

        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.ceiling
        }

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Ok(DummyHandle)
        }

        fn spawn_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            _budget_ms: u64,
        ) -> Result<Self::Handle, ProcessError> {
            Ok(DummyHandle)
        }

        fn spawn_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, ProcessFailure> {
            Ok(DummyHandle)
        }

        fn spawn_with_env_policy(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, ProcessFailure> {
            Ok(DummyHandle)
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn types_covers_gate_steps_bounded_lists_and_plan_load_errors(
            tr_raw in 1u16..=64u16,
            try_raw in 1u8..=3u8,
        ) {
            // BlockedPollCount Default + FromStr parse error & range error
            prop_assert_eq!(BlockedPollCount::default(), BlockedPollCount::ZERO);
            prop_assert!(BlockedPollCount::from_str("abc").is_err());
            prop_assert!(BlockedPollCount::from_str("10000000001").is_err());
            prop_assert_eq!(BlockedPollCount::from_str("0").ok(), Some(BlockedPollCount::ZERO));

            // SyntheticStepPresence
            prop_assert!(SyntheticStepPresence::from_present(true).is_present());
            prop_assert!(!SyntheticStepPresence::from_present(false).is_present());

            // BoundedListError Display/accessors + BoundedList clone/hash/default/try_new
            let err = BoundedListError::new(5, 3);
            prop_assert_eq!(err.actual(), 5);
            prop_assert_eq!(err.max(), 3);
            prop_assert!(err.to_string().contains('5'));
            let bl_def: BoundedList<u32, 4> = BoundedList::default();
            let bl_ok = BoundedList::<u32, 4>::try_new(vec![1, 2]);
            prop_assert!(bl_ok.is_ok());
            if let Ok(bl) = bl_ok {
                let bl_clone = bl.clone();
                let mut h1 = DefaultHasher::new();
                let mut h2 = DefaultHasher::new();
                bl.hash(&mut h1);
                bl_clone.hash(&mut h2);
                prop_assert_eq!(h1.finish(), h2.finish());
                prop_assert_eq!(bl_def.as_slice().len(), 0);
            }
            prop_assert!(BoundedList::<u32, 2>::try_new(vec![1, 2, 3]).is_err());

            // CompiledStepSummary Gate & GatePass + all accessors
            if let (Some(tr), Ok(tid), Some(try_nz), Ok(wd)) = (
                TransitionId::try_from_u16(tr_raw),
                TaskId::try_new("T-GATE".to_owned()),
                core::num::NonZeroU8::new(try_raw),
                WorkingDir::try_new("/workspace/gate".to_owned()),
            ) && let Ok(try_num) = TaskTryNumber::try_new(try_nz)
                && let Ok(attempt) = TaskAttempt::try_new(try_num, MaxTaskTries::const_new::<3>())
                && let Ok(bg) = BoundGate::try_new(CapabilityId::const_new::<2025>(), tid.clone(), attempt)
                && let Ok(bgp) = BoundGatePass::try_new(CapabilityId::const_new::<3049>(), tid.clone(), attempt)
                && let Ok(title) = TaskTitle::try_new("T".to_owned())
                && let Ok(bt) = BoundTask::try_from_plan_task(
                    CapabilityId::const_new::<1001>(),
                    &PlanTask::new(tid.clone(), title, TaskStatus::Pending),
                )
            {
                let gate_step = CompiledStepSummary::Gate {
                    transition_id: tr,
                    gate: bg,
                    working_dir: wd.clone(),
                };
                let pass_step = CompiledStepSummary::GatePass {
                    transition_id: tr,
                    gate_pass: bgp,
                };
                let task_step = CompiledStepSummary::Task {
                    transition_id: tr,
                    task: bt,
                    working_dir: wd,
                };
                let fork_step = CompiledStepSummary::PlanFork { transition_id: tr };
                prop_assert_eq!(gate_step.capability_id(), CapabilityId::const_new::<2025>());
                prop_assert_eq!(pass_step.capability_id(), CapabilityId::const_new::<3049>());
                prop_assert_eq!(gate_step.transition_id(), tr);
                prop_assert_eq!(pass_step.transition_id(), tr);
                prop_assert_eq!(gate_step.kind(), PlanStepKind::Gate);
                prop_assert_eq!(pass_step.kind(), PlanStepKind::GatePass);
                prop_assert!(gate_step.task().is_none());
                prop_assert!(pass_step.task().is_none());
                prop_assert!(gate_step.joined_leaves().is_none());
                prop_assert!(pass_step.joined_leaves().is_none());
                prop_assert_eq!(gate_step.attempt(), Some(attempt));
                prop_assert_eq!(pass_step.attempt(), Some(attempt));
                prop_assert_eq!(task_step.attempt(), None);
                prop_assert_eq!(fork_step.attempt(), None);
                prop_assert_eq!(gate_step.task_id(), Some(&tid));
                prop_assert_eq!(pass_step.task_id(), Some(&tid));
                prop_assert!(gate_step.title().is_none());
                prop_assert!(pass_step.title().is_none());
                prop_assert!(gate_step.status().is_none());
                prop_assert!(pass_step.status().is_none());
                prop_assert!(gate_step.depends_on().is_empty());
                prop_assert!(pass_step.depends_on().is_empty());
                prop_assert!(gate_step.git_branch().is_none());
                prop_assert!(pass_step.git_branch().is_none());
                prop_assert!(gate_step.working_dir().is_some());
                prop_assert!(pass_step.working_dir().is_none());

                // CompiledStepList try_new ok/err & Deref & Default
                let csl_ok = CompiledStepList::try_new(vec![fork_step.clone(), gate_step, pass_step]);
                prop_assert!(csl_ok.is_ok_and(|l| l.len() == 3));
                prop_assert!(CompiledStepList::try_new(vec![fork_step; MAX_COMPILED_STEPS + 1]).is_err());
                prop_assert!(CompiledStepList::default().is_empty());

                // InDoubtJobSummary clone + InDoubtJobList try_new ok/err & clone & default & Deref
                let item = InDoubtJobSummary {
                    job_id: JobId::const_new::<1>(),
                    scope_id: ROOT_SCOPE_ID,
                    transition_id: tr,
                    task_id: Some(tid),
                };
                let item_c = item.clone();
                prop_assert_eq!(&item_c, &item);
                let idl = InDoubtJobList::try_new(vec![item.clone()]);
                prop_assert!(idl.is_ok());
                if let Ok(l) = idl {
                    let lc = l.clone();
                    prop_assert_eq!(lc.len(), 1);
                    prop_assert_eq!(l.as_slice().len(), 1);
                }
                prop_assert!(InDoubtJobList::default().is_empty());
                prop_assert!(InDoubtJobList::try_new(vec![item; 65_537]).is_err());
            }

            // load_and_compile_plan_with_mode error branches (missing, dir read error, oversized, invalid UTF-8, empty yaml, bad yaml, compile error)
            if let Ok(tmp) = PropPlanDir::new() {
                let missing = tmp.0.join("missing.yaml");
                if let Ok(pp) = PlanPath::try_new(missing.to_string_lossy().into_owned()) {
                    prop_assert!(load_and_compile_plan_with_mode(&pp, PlanFilterMode::Runnable, CompileMode::Direct).is_err());
                }
                // Opening a directory succeeds on Unix, then read_to_end fails with EISDIR!
                #[cfg(unix)]
                if let Ok(pp_dir) = PlanPath::try_new(tmp.0.to_string_lossy().into_owned()) {
                    prop_assert!(load_and_compile_plan_with_mode(&pp_dir, PlanFilterMode::Runnable, CompileMode::Direct).is_err());
                }
                let big_path = tmp.0.join("big.yaml");
                prop_assert!(fs::write(&big_path, vec![b' '; symbiote_plan::MAX_PLAN_YAML_BYTES + 1]).is_ok());
                if let Ok(pp) = PlanPath::try_new(big_path.to_string_lossy().into_owned()) {
                    prop_assert!(load_and_compile_plan_with_mode(&pp, PlanFilterMode::Runnable, CompileMode::Direct).is_err());
                }
                let bad_utf8 = tmp.0.join("bad_utf8.yaml");
                prop_assert!(fs::write(&bad_utf8, [0xffu8, 0xfeu8]).is_ok());
                if let Ok(pp) = PlanPath::try_new(bad_utf8.to_string_lossy().into_owned()) {
                    prop_assert!(load_and_compile_plan_with_mode(&pp, PlanFilterMode::Runnable, CompileMode::Direct).is_err());
                }
                let empty_yaml = tmp.0.join("empty.yaml");
                prop_assert!(fs::write(&empty_yaml, "").is_ok());
                if let Ok(pp) = PlanPath::try_new(empty_yaml.to_string_lossy().into_owned()) {
                    prop_assert!(load_and_compile_plan_with_mode(&pp, PlanFilterMode::Runnable, CompileMode::Direct).is_err());
                }
                let bad_yaml = tmp.0.join("bad_syntax.yaml");
                prop_assert!(fs::write(&bad_yaml, "tasks: [not: valid: yaml\n").is_ok());
                if let Ok(pp) = PlanPath::try_new(bad_yaml.to_string_lossy().into_owned()) {
                    prop_assert!(load_and_compile_plan_with_mode(&pp, PlanFilterMode::Runnable, CompileMode::Direct).is_err());
                }
                let no_runnable = tmp.0.join("completed_only.yaml");
                prop_assert!(fs::write(&no_runnable, "tasks:\n- id: T-1\n  title: Done\n  status: completed\n").is_ok());
                if let Ok(pp) = PlanPath::try_new(no_runnable.to_string_lossy().into_owned()) {
                    prop_assert!(load_and_compile_plan_with_mode(&pp, PlanFilterMode::Runnable, CompileMode::Direct).is_err());
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn ndjson_covers_every_fact_variant_and_auxiliary_formatter(
            job_raw in 1u64..=32u64,
            ticks in 0usize..=100usize,
            blocked in 0u64..=100u64,
        ) {
            if let (Ok(tmp), Some(job), Some(job2), Ok(e1), Ok(e2), Ok(digest), Ok(guidance)) = (
                PropPlanDir::new(),
                JobId::try_from_u64(job_raw),
                JobId::try_from_u64(job_raw + 1),
                EventId::try_new(1, 1),
                EventId::try_new(1, 2),
                ArtifactDigest::from_bytes(b"ndjson-desc"),
                symbiote_runtime::SteeringGuidance::try_new("focus on tests".to_owned()),
            ) {
                let yaml = "tasks:\n- id: T-1\n  title: One\n  status: pending\n";
                let file_path = tmp.0.join("gate.yaml");
                prop_assert!(fs::write(&file_path, yaml).is_ok());
                if let Ok(pp) = PlanPath::try_new(file_path.to_string_lossy().into_owned())
                    && let Ok(compiled) = load_and_compile_plan_with_mode(
                        &pp,
                        PlanFilterMode::Runnable,
                        CompileMode::GateLoop(MaxTaskTries::const_new::<2>()),
                    )
                    && let Ok(sub_wf) = symbiote_atlas::sequence(vec![CapabilityId::const_new::<1>()])
                {
                    let sid = SessionId::const_new::<1>();
                    let ctx1 = ContextId::const_new::<1>();
                    let ctx2 = ContextId::const_new::<2>();
                    let tr1 = TransitionId::const_new::<1>();
                    let tag1 = GuardTag::const_new::<1>();
                    let tok = KernelToken::new(e1, ctx1, tag1);
                    let rev1 = RevisionId::const_new::<1>();
                    let rev2 = RevisionId::const_new::<2>();
                    let child_scope = ScopeInstanceId::const_new::<2>();
                    let wit = symbiote_kernel::RetryWitnessId::from(job);

                    let facts: Vec<Fact> = vec![
                        Fact::SessionStarted {
                            session: sid,
                            workflow: sub_wf,
                            initial_context_id: ctx1,
                            entry_outcome: tag1,
                            run_salt: None,
                            causes: Vec::new(),
                        },
                        Fact::JobCreated {
                            scope: ROOT_SCOPE_ID,
                            revision: rev1,
                            job,
                            transition: tr1,
                            input_tokens: vec![(PortKind::Dependency, tok)],
                            causes: Vec::new(),
                        },
                        Fact::JobSubmitted {
                            job,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: Some(digest),
                            consumed_guidance_count: None,
                            causes: Vec::new(),
                        },
                        Fact::JobRunning { job, causes: Vec::new() },
                        Fact::JobInDoubt { job, causes: Vec::new() },
                        Fact::JobSucceeded {
                            job,
                            outcome: tag1,
                            output_context_id: ctx2,
                            proposed_expansion: None,
                            causes: Vec::new(),
                        },
                        Fact::JobFailed { job, reason: FailureKind::CapabilityError, causes: Vec::new() },
                        Fact::JobFailed { job, reason: FailureKind::ValidationRejected, causes: Vec::new() },
                        Fact::JobFailed { job, reason: FailureKind::TimedOut, causes: Vec::new() },
                        Fact::JobFailed { job, reason: FailureKind::Cancelled, causes: Vec::new() },
                        Fact::JobCancelled { job, causes: Vec::new() },
                        Fact::JobRetried {
                            superseded: job,
                            replacement: job2,
                            evidence_event: e2,
                            causes: Vec::new(),
                        },
                        Fact::CancelRequested { job, causes: Vec::new() },
                        Fact::CancelAcknowledged { job, causes: Vec::new() },
                        Fact::RetryEvidenceRecorded {
                            job,
                            evidence: symbiote_kernel::RetrySafetyEvidence::typed_semantics(wit),
                            causes: Vec::new(),
                        },
                        Fact::LateNotificationRecorded {
                            job,
                            detail: "late".to_owned(),
                            causes: Vec::new(),
                        },
                        Fact::SpliceAdmitted {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: e2,
                            new_revision: rev2,
                            causes: Vec::new(),
                        },
                        Fact::SpliceRejected {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: e2,
                            reason: SpliceRejectionReason::UnknownTargetTransition,
                            causes: Vec::new(),
                        },
                        Fact::CompositeEntered {
                            parent_scope: ROOT_SCOPE_ID,
                            parent_revision: rev1,
                            child_scope,
                            transition: tr1,
                            consumed_tokens: vec![tok],
                            entry_context_id: ctx1,
                            entry_outcome: tag1,
                            causes: Vec::new(),
                        },
                        Fact::CompositeEntryRejected {
                            parent_scope: ROOT_SCOPE_ID,
                            parent_revision: rev1,
                            transition: tr1,
                            consumed_tokens: vec![tok],
                            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            causes: Vec::new(),
                        },
                        Fact::CompositeExited {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope,
                            exit_token: tok,
                            causes: Vec::new(),
                        },
                        Fact::AdmissionsPaused { session: Some(sid), causes: Vec::new() },
                        Fact::AdmissionsResumed { session: Some(sid), causes: Vec::new() },
                        Fact::SteeringGuidanceQueued { session: Some(sid), guidance, causes: Vec::new() },
                        Fact::SessionCompleted { session: sid, head_context_id: ctx2, causes: Vec::new() },
                        Fact::SessionCancelled { session: sid, causes: Vec::new() },
                        Fact::ContextUpdated {
                            session: sid,
                            previous_head: ctx1,
                            context_id: ctx2,
                            causes: Vec::new(),
                        },
                    ];

                    let diag = CliFailureDiagnostic::try_new(
                        CliFailureClass::SpawnFailed,
                        Some(ProcessExit::Exited(ExitCode::const_new::<2>())),
                        None,
                    )
                    .ok();

                    for fact in facts {
                        let mut log = EventLog::new();
                        if let Ok(acc) = log.admit(Proposal::new(e1, fact), |_, _| Ok::<(), ()>(())) {
                            let line_plain = format_fact_progress_ndjson(&acc, &compiled);
                            let line_diag = format_fact_progress_ndjson_with_diagnostic(
                                &acc,
                                &compiled,
                                diag.as_ref(),
                            );
                            prop_assert!(!line_plain.contains('\n'));
                            prop_assert!(!line_diag.contains('\n'));
                            prop_assert!(serde_json::from_str::<serde_json::Value>(&line_plain).is_ok());
                            prop_assert!(serde_json::from_str::<serde_json::Value>(&line_diag).is_ok());
                        }
                    }

                    // Auxiliary NDJSON formatters
                    for line in [
                        format_report_refused_ndjson(e1, "stale"),
                        format_report_dropped_ndjson(
                            job,
                            &ReportDropCause::NumberUsed {
                                seq: symbiote_runtime::JobReportSeq::INITIAL,
                                other_recorded: true,
                            },
                        ),
                        format_session_recovered_ndjson(sid, ticks),
                        format_completed_ndjson(sid, ticks, blocked, ticks),
                        format_halted_ndjson(HaltKind::Idle),
                        format_halted_ndjson(HaltKind::Stuck),
                        format_in_doubt_halted_ndjson(&InDoubtJobList::default()),
                        format_process_containment_ndjson(ContainmentTier::FullContainment),
                        format_process_containment_ndjson(ContainmentTier::ProcessGroupOnly),
                        format_interrupted_ndjson(&crate::InterruptResumability::Clean(BudgetStopResumability::Resumable), &[job]),
                        format_interrupted_ndjson(&crate::InterruptResumability::Clean(BudgetStopResumability::Transient), &[]),
                    ] {
                        prop_assert!(!line.contains('\n'));
                        prop_assert!(serde_json::from_str::<serde_json::Value>(&line).is_ok());
                    }
                }
            }
        }

        #[cfg(unix)]
        #[test]
        fn platform_covers_identity_checks_anchors_and_temp_file_cleanup(_dummy in 0u8..=4u8) {
            use crate::plan_runner::platform::{
                PlanDirAnchor, PlanFileIdentity, PlanIdentityOutcome, PlanPathIdentityCheck,
                classify_plan_dir_and_file_identity, cleanup_uninspected_temp_plan_file_for_meta,
                create_temp_plan_bindings_file, create_temp_plan_bindings_file_with,
                ensure_plan_dir_identity_matches, plan_path_identity_check,
            };

            if let Ok(tmp) = PropPlanDir::new() {
                let f1_path = tmp.0.join("f1");
                let f2_path = tmp.0.join("f2");
                prop_assert!(fs::write(&f1_path, b"1").is_ok());
                prop_assert!(fs::write(&f2_path, b"2").is_ok());
                if let (Ok(m1), Ok(m2)) = (fs::metadata(&f1_path), fs::metadata(&f2_path)) {
                    use std::os::unix::fs::MetadataExt as _;
                    let exp = (m1.dev(), m1.ino());
                    prop_assert_eq!(
                        plan_path_identity_check(exp, Ok(m1), &f1_path, "op").ok(),
                        Some(PlanPathIdentityCheck::Matches)
                    );
                    prop_assert_eq!(
                        plan_path_identity_check(exp, Ok(m2), &f2_path, "op").ok(),
                        Some(PlanPathIdentityCheck::Mismatch)
                    );
                    prop_assert_eq!(
                        plan_path_identity_check(
                            exp,
                            Err(io::Error::from(io::ErrorKind::NotFound)),
                            &f1_path,
                            "op",
                        )
                        .ok(),
                        Some(PlanPathIdentityCheck::Missing)
                    );
                    prop_assert!(
                        plan_path_identity_check(
                            exp,
                            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                            &f1_path,
                            "op",
                        )
                        .is_err()
                    );
                }

                // PlanDirAnchor open_with error paths, arm_lock_error, sync_all_with
                prop_assert!(
                    PlanDirAnchor::open_with(
                        &tmp.0,
                        |_| Err(io::Error::other("open fail")),
                        fs::File::metadata,
                    )
                    .is_err()
                );
                prop_assert!(
                    PlanDirAnchor::open_with(
                        &tmp.0,
                        |p| fs::File::open(p),
                        |_| Err(io::Error::other("meta fail")),
                    )
                    .is_err()
                );
                if let Ok(anchor) = PlanDirAnchor::open(&tmp.0) {
                    anchor.arm_lock_error();
                    prop_assert!(anchor.lock_exclusive(&tmp.0).is_err());
                    prop_assert!(anchor.lock_exclusive(&tmp.0).is_ok());
                    prop_assert!(anchor.sync_all_with(&tmp.0, |_| Ok(())).is_ok());
                    prop_assert!(anchor.sync_all_with(&tmp.0, |_| Err(io::Error::other("sync fail"))).is_err());
                    prop_assert!(anchor.ensure_matches(&tmp.0).is_ok());

                    // ensure_plan_dir_identity_matches all arms
                    let io_err = AppError::Io { operation: "op", detail: "boom".to_owned() };
                    prop_assert!(ensure_plan_dir_identity_matches(Ok(PlanPathIdentityCheck::Matches), &tmp.0).is_ok());
                    prop_assert!(ensure_plan_dir_identity_matches(Ok(PlanPathIdentityCheck::Missing), &tmp.0).is_err());
                    prop_assert!(ensure_plan_dir_identity_matches(Ok(PlanPathIdentityCheck::Mismatch), &tmp.0).is_err());
                    prop_assert!(ensure_plan_dir_identity_matches(Err(io_err.clone()), &tmp.0).is_err());

                    // classify_plan_dir_and_file_identity all arms
                    let c_ok = classify_plan_dir_and_file_identity(
                        Ok(PlanPathIdentityCheck::Matches),
                        Ok(PlanPathIdentityCheck::Matches),
                        &f1_path,
                        "op",
                    );
                    let is_matches = matches!(c_ok, PlanIdentityOutcome::Matches);
                    prop_assert!(is_matches);
                    for dir_r in [
                        Ok(PlanPathIdentityCheck::Missing),
                        Ok(PlanPathIdentityCheck::Mismatch),
                        Err(io_err.clone()),
                    ] {
                        let out = classify_plan_dir_and_file_identity(
                            dir_r,
                            Ok(PlanPathIdentityCheck::Matches),
                            &f1_path,
                            "op",
                        );
                        let is_not_matches = !matches!(out, PlanIdentityOutcome::Matches);
                        prop_assert!(is_not_matches);
                    }
                    for file_r in [
                        Ok(PlanPathIdentityCheck::Missing),
                        Ok(PlanPathIdentityCheck::Mismatch),
                        Err(io_err.clone()),
                    ] {
                        let out = classify_plan_dir_and_file_identity(
                            Ok(PlanPathIdentityCheck::Matches),
                            file_r,
                            &f1_path,
                            "op",
                        );
                        let is_not_matches = !matches!(out, PlanIdentityOutcome::Matches);
                        prop_assert!(is_not_matches);
                    }

                    // PlanFileIdentity::from_file_with + create_temp_plan_bindings_file_with + cleanup_uninspected_temp_plan_file_for_meta
                    if let Ok(file_h) = fs::File::open(&f1_path) {
                        let fstat_err = PlanFileIdentity::from_file_with(&file_h, &f1_path, |_| {
                            Err(io::Error::other("fstat fail"))
                        });
                        prop_assert!(fstat_err.is_err());
                        if let Ok(fid) = PlanFileIdentity::from_file_with(&file_h, &f1_path, fs::File::metadata) {
                            // retry_identity Err
                            let e1 = cleanup_uninspected_temp_plan_file_for_meta(
                                &anchor,
                                &tmp.0,
                                &f1_path,
                                Err(io_err.clone()),
                                fs::symlink_metadata(&f1_path),
                                io_err.clone(),
                                &mut |_| Ok(()),
                            );
                            let is_io1 = matches!(e1, AppError::Io { .. });
                            prop_assert!(is_io1);

                            // lock failure during cleanup
                            anchor.arm_lock_error();
                            let e2 = cleanup_uninspected_temp_plan_file_for_meta(
                                &anchor,
                                &tmp.0,
                                &f1_path,
                                Ok(fid),
                                fs::symlink_metadata(&f1_path),
                                io_err.clone(),
                                &mut |_| Ok(()),
                            );
                            let is_io2 = matches!(e2, AppError::Io { .. });
                            prop_assert!(is_io2);

                            // remove Ok vs remove Err
                            let e3 = cleanup_uninspected_temp_plan_file_for_meta(
                                &anchor,
                                &tmp.0,
                                &f1_path,
                                Ok(fid),
                                fs::symlink_metadata(&f1_path),
                                io_err.clone(),
                                &mut |_| Ok(()),
                            );
                            prop_assert_eq!(e3, io_err.clone());
                            let e4 = cleanup_uninspected_temp_plan_file_for_meta(
                                &anchor,
                                &tmp.0,
                                &f1_path,
                                Ok(fid),
                                fs::symlink_metadata(&f1_path),
                                io_err,
                                &mut |_| Err(io::Error::other("unlink fail")),
                            );
                            let is_io4 = matches!(e4, AppError::Io { .. });
                            prop_assert!(is_io4);
                        }
                    }

                    // create_temp_plan_bindings_file_with open err, meta err (first fail then ok), and real create_temp_plan_bindings_file
                    let tmp_a = tmp.0.join("tmp_a");
                    let mut rem = |p: &Path| fs::remove_file(p);
                    prop_assert!(
                        create_temp_plan_bindings_file_with(
                            &anchor,
                            &tmp.0,
                            &tmp_a,
                            |_| Err(io::Error::other("open fail")),
                            fs::File::metadata,
                            &mut rem,
                        )
                        .is_err()
                    );
                    let mut meta_calls = 0usize;
                    let meta_fail_res = create_temp_plan_bindings_file_with(
                        &anchor,
                        &tmp.0,
                        &tmp_a,
                        |p| fs::OpenOptions::new().create_new(true).write(true).open(p),
                        |f| {
                            meta_calls += 1;
                            if meta_calls == 1 {
                                Err(io::Error::other("first meta fail"))
                            } else {
                                f.metadata()
                            }
                        },
                        &mut rem,
                    );
                    prop_assert!(meta_fail_res.is_err());
                    let tmp_b = tmp.0.join("tmp_b");
                    let created = create_temp_plan_bindings_file(&anchor, &tmp.0, &tmp_b, &mut rem);
                    prop_assert!(created.is_ok());
                    drop(created);
                    drop(fs::remove_file(&tmp_b));
                }
            }
        }

        #[test]
        fn routing_covers_spawner_budgets_workdirs_instructions_and_gate_routing(
            ceiling_opt in prop::option::of(1u16..=30u16),
            timeout_opt in prop::option::of(1u16..=30u16),
            budget_opt in prop::option::of(prop_oneof![Just(0u64), 100u64..=5_000u64]),
            has_desc in any::<bool>(),
            has_branch in any::<bool>(),
            try_num_raw in 1u8..=2u8,
        ) {
            let ceiling = ceiling_opt.and_then(|v| core::num::NonZeroU16::new(v).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()));
            let timeout = timeout_opt.and_then(|v| core::num::NonZeroU16::new(v).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()));
            let _ = shortest_pinned_limit(timeout, ceiling, budget_opt);
            prop_assert_eq!(shortest_pinned_limit(None, None, Some(500)), Some((CliTimeoutSecs::DEFAULT, 500)));
            prop_assert_eq!(shortest_pinned_limit(None, None, None), None);

            // validated_working_dir: valid, invalid, leading/trailing whitespace
            prop_assert!(validated_working_dir("wd", "/tmp").is_ok());
            prop_assert!(validated_working_dir("wd", "").is_err());
            prop_assert!(validated_working_dir("wd", " /tmp").is_err());
            prop_assert!(checked_prompt_text(String::new()).is_err());

            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt as _;
                let bad_os = std::ffi::OsStr::from_bytes(&[0xff, 0xfe]);
                prop_assert!(path_to_utf8_str("f", "lbl", Path::new(bad_os)).is_err());
            }

            if let Ok(tmp) = PropPlanDir::new() {
                let canon_tmp = fs::canonicalize(&tmp.0).unwrap_or_else(|_| tmp.0.clone());
                let other_dir = tmp.0.join("other");
                prop_assert!(fs::create_dir_all(&other_dir).is_ok());
                let canon_other = fs::canonicalize(&other_dir).unwrap_or_else(|_| other_dir.clone());
                let missing_dir = tmp.0.join("missing");

                if let (Ok(prog), Ok(wd_canon), Ok(wd_missing)) = (
                    ProgramName::try_new("echo".to_owned()),
                    WorkingDir::try_new(canon_tmp.to_string_lossy().into_owned()),
                    WorkingDir::try_new(missing_dir.to_string_lossy().into_owned()),
                ) {
                    let spec_none = CommandSpec {
                        program: prog.clone(),
                        args: CommandArgs::default(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    let spec_ok = CommandSpec {
                        program: prog.clone(),
                        args: CommandArgs::default(),
                        stdin: CommandStdin::empty(),
                        working_dir: Some(wd_canon.clone()),
                    };
                    let spec_missing = CommandSpec {
                        program: prog,
                        args: CommandArgs::default(),
                        stdin: CommandStdin::empty(),
                        working_dir: Some(wd_missing),
                    };

                    // verify_pinned_working_dir_with all arms
                    prop_assert!(verify_pinned_working_dir_with(&spec_none, &mut |p| fs::canonicalize(p)).is_ok());
                    prop_assert!(verify_pinned_working_dir_with(&spec_ok, &mut |p| fs::canonicalize(p)).is_ok());
                    prop_assert!(verify_pinned_working_dir_with(&spec_missing, &mut |p| fs::canonicalize(p)).is_err());
                    prop_assert!(
                        verify_pinned_working_dir_with(&spec_ok, &mut |_| Err(io::Error::other("canon fail")))
                            .is_err()
                    );
                    prop_assert!(
                        verify_pinned_working_dir_with(&spec_ok, &mut |_| Ok(canon_other.clone()))
                            .is_err()
                    );

                    // PinnedWorktreeSpawner with fast clock & stepping-timeout clock
                    let mut sp_ok = PinnedWorktreeSpawner::new(
                        ConfigurableRoutingSpawner { ceiling },
                        SteppingClock::new(1),
                    );
                    let _ = sp_ok.max_timeout();
                    prop_assert!(sp_ok.spawn(&spec_ok).is_ok());
                    prop_assert!(sp_ok.spawn_with_timeout(&spec_ok, CliTimeoutSecs::const_new::<5>()).is_ok());
                    prop_assert!(sp_ok.spawn_with_budget(&spec_ok, CliTimeoutSecs::const_new::<5>(), 500).is_ok());
                    prop_assert!(sp_ok.spawn_with_budget(&spec_ok, CliTimeoutSecs::const_new::<5>(), 0).is_err());
                    prop_assert!(sp_ok.spawn_with_stop_handle(&spec_ok, timeout, Some(0)).is_err());
                    prop_assert!(sp_ok.spawn_with_stop_handle(&spec_ok, timeout, Some(500)).is_ok());
                    prop_assert!(
                        sp_ok
                            .spawn_with_env_policy(&spec_ok, &ChildEnvPolicy::minimal(), timeout, Some(500))
                            .is_ok()
                    );

                    let mut sp_none_ceil = PinnedWorktreeSpawner::new(
                        ConfigurableRoutingSpawner { ceiling: None },
                        SteppingClock::new(1),
                    );
                    prop_assert!(sp_none_ceil.spawn(&spec_ok).is_ok());
                    // verify_pinned_working_dir error propagation inside PinnedWorktreeSpawner
                    prop_assert!(sp_none_ceil.spawn(&spec_missing).is_err());
                    prop_assert!(sp_none_ceil.spawn_with_timeout(&spec_missing, CliTimeoutSecs::const_new::<5>()).is_err());

                    // Bare plan_path with empty parent -> "." fallback + missing parent dir under Execute
                    if let Ok(bare_pp) = PlanPath::try_new("bare.yaml".to_owned()) {
                        prop_assert!(
                            fallback_plan_working_dir_with(
                                &bare_pp,
                                ExecutionMode::DryRun,
                                &mut |p| fs::canonicalize(p),
                                &mut |p| std::path::absolute(p),
                            )
                            .is_ok()
                        );
                    }
                    if let Ok(miss_pp) = PlanPath::try_new(tmp.0.join("no_dir/p.yaml").to_string_lossy().into_owned())
                        && let Ok(real_y) = PlanPath::try_new(tmp.0.join("real_plan.yaml").to_string_lossy().into_owned())
                    {
                        prop_assert!(fs::write(tmp.0.join("real_plan.yaml"), "tasks:\n- id: T-1\n  title: One\n  status: pending\n  git_worktree_path: no_such_wt\n").is_ok());
                        if let Ok(comp_wt) = load_and_compile_plan(&real_y, PlanFilterMode::Runnable) {
                            prop_assert!(build_plan_router(&real_y, &comp_wt, ExecutionMode::Execute).is_err());
                            prop_assert!(build_plan_router(&miss_pp, &comp_wt, ExecutionMode::Execute).is_err());
                            prop_assert!(build_plan_router(&miss_pp, &comp_wt, ExecutionMode::DryRun).is_ok());
                        }
                    }

                    // Clock advances >= limit_ms during verify_pinned_working_dir -> TimedOut!
                    let mut sp_expire = PinnedWorktreeSpawner::new(
                        ConfigurableRoutingSpawner { ceiling: Some(CliTimeoutSecs::const_new::<1>()) },
                        SteppingClock::new(5_000),
                    );
                    prop_assert!(sp_expire.spawn(&spec_ok).is_err());
                    prop_assert!(sp_expire.spawn_with_timeout(&spec_ok, CliTimeoutSecs::const_new::<1>()).is_err());
                    prop_assert!(sp_expire.spawn_with_budget(&spec_ok, CliTimeoutSecs::const_new::<1>(), 100).is_err());

                    // fallback_plan_working_dir_with all arms
                    if let Ok(pp) = PlanPath::try_new(tmp.0.join("p.yaml").to_string_lossy().into_owned()) {
                        prop_assert!(
                            fallback_plan_working_dir_with(
                                &pp,
                                ExecutionMode::DryRun,
                                &mut |_| Err(io::Error::other("c")),
                                &mut |p| std::path::absolute(p),
                            )
                            .is_ok()
                        );
                        prop_assert!(
                            fallback_plan_working_dir_with(
                                &pp,
                                ExecutionMode::DryRun,
                                &mut |_| Err(io::Error::other("c")),
                                &mut |_| Err(io::Error::other("a")),
                            )
                            .is_err()
                        );
                        prop_assert!(
                            fallback_plan_working_dir_with(
                                &pp,
                                ExecutionMode::Execute,
                                &mut |_| Err(io::Error::other("c")),
                                &mut |p| std::path::absolute(p),
                            )
                            .is_err()
                        );
                    }

                    // resolve_task_working_dir_with + render_task_instructions
                    let _ = try_num_raw;
                    if let (Ok(tid), Ok(title)) = (
                        TaskId::try_new("T-R".to_owned()),
                        TaskTitle::try_new("Route Task".to_owned()),
                    ) {
                        let mut pt = PlanTask::new(tid, title, TaskStatus::Pending);
                        if has_desc && let Ok(desc) = TaskDescription::try_new("desc body".to_owned()) {
                            pt = pt.with_description(desc);
                        }
                        if has_branch && let Ok(br) = TaskBranch::try_new("dkubb/add/r".to_owned()) {
                            pt = pt.with_git_branch(br);
                        }
                        if let Ok(wt_abs) = TaskWorktreePath::try_new(canon_other.to_string_lossy().into_owned()) {
                            pt = pt.with_git_worktree_path(wt_abs);
                        }
                        if let Ok(bt) = BoundTask::try_from_plan_task(
                            CapabilityId::const_new::<1001>(),
                            &pt,
                        ) {
                            prop_assert!(render_task_instructions(&bt).is_ok());
                            prop_assert!(
                                resolve_task_working_dir_with(&bt, &wd_canon, ExecutionMode::Execute, &mut |p| fs::canonicalize(p))
                                    .is_ok()
                            );
                            prop_assert!(
                                resolve_task_working_dir_with(
                                    &bt,
                                    &wd_canon,
                                    ExecutionMode::Execute,
                                    &mut |_| Err(io::Error::other("c fail")),
                                )
                                .is_err()
                            );
                            prop_assert!(
                                resolve_task_working_dir_with(
                                    &bt,
                                    &wd_canon,
                                    ExecutionMode::DryRun,
                                    &mut |p| fs::canonicalize(p),
                                )
                                .is_ok()
                            );
                            prop_assert!(
                                resolve_task_working_dir_with(
                                    &bt,
                                    &wd_canon,
                                    ExecutionMode::DryRun,
                                    &mut |_| Err(io::Error::other("c fail")),
                                )
                                .is_ok()
                            );
                        }
                        // Missing worktree under Execute
                        if let Ok(wt_miss) = TaskWorktreePath::try_new("no-such-wt".to_owned()) {
                            let pt_miss = pt.with_git_worktree_path(wt_miss);
                            if let Ok(bt_miss) = BoundTask::try_from_plan_task(
                                CapabilityId::const_new::<1001>(),
                                &pt_miss,
                            ) {
                                prop_assert!(
                                    resolve_task_working_dir_with(
                                        &bt_miss,
                                        &wd_canon,
                                        ExecutionMode::Execute,
                                        &mut |p| fs::canonicalize(p),
                                    )
                                    .is_err()
                                );
                            }
                        }
                    }

                    // insert_plan_route overflow (MAX_TASK_ROUTES)
                    let mut big_router = symbiote_adapter_cli::CapabilityTaskRouter::new();
                    let mut hit_err = false;
                    for i in 1u16..=4_200u16 {
                        if let Some(tr) = TransitionId::try_from_u16(i.min(1024))
                            && let Some(cap) = CapabilityId::try_from_u16(i)
                        {
                            let key = TaskRouteKey::new(
                                ScopeInstanceId::const_new::<1>(),
                                tr,
                                cap,
                            );
                            let route = symbiote_adapter_cli::TaskRoute::Synthetic(
                                symbiote_adapter_cli::SyntheticOutcome::empty(GuardTag::const_new::<1>()),
                            );
                            if insert_plan_route(&mut big_router, key, route).is_err() {
                                hit_err = true;
                                break;
                            }
                        }
                    }
                    prop_assert!(hit_err);

                    // build_plan_router_with_gates: GateLoop with None policy (error) vs Some policy (ok)
                    let gate_yaml = "tasks:\n- id: T-A\n  title: A\n  status: pending\n- id: T-B\n  title: B\n  status: pending\n  depends_on:\n  - T-A\n";
                    let gp = tmp.0.join("gate_route.yaml");
                    prop_assert!(fs::write(&gp, gate_yaml).is_ok());
                    if let Ok(pp) = PlanPath::try_new(gp.to_string_lossy().into_owned())
                        && let Ok(compiled) = load_and_compile_plan_with_mode(
                            &pp,
                            PlanFilterMode::Runnable,
                            CompileMode::GateLoop(MaxTaskTries::const_new::<2>()),
                        )
                    {
                        prop_assert!(
                            build_plan_router_with_gates(&pp, &compiled, ExecutionMode::DryRun, None).is_err()
                        );
                        if let Ok(line) = GateCommandLine::try_new("true".to_owned()) {
                            let cfg = GateCliConfig {
                                source: GateSpecSource::Commands(vec![line]),
                                max_tries: MaxTaskTries::const_new::<2>(),
                            };
                            let built = build_plan_router_with_gates(
                                &pp,
                                &compiled,
                                ExecutionMode::DryRun,
                                Some(&cfg),
                            );
                            prop_assert!(built.is_ok());
                            if let Ok((_, _, steps, _, _)) = built {
                                prop_assert!(
                                    validate_concurrent_write_workdirs(
                                        steps.as_slice(),
                                        CliExecutionMode::WorkspaceWrite,
                                        Capacity::const_new::<2>(),
                                    )
                                    .is_ok()
                                );
                                prop_assert!(
                                    validate_concurrent_write_workdirs(
                                        steps.as_slice(),
                                        CliExecutionMode::ReadOnly,
                                        Capacity::const_new::<2>(),
                                    )
                                    .is_ok()
                                );
                                // Reverse steps order so descendant T-B precedes ancestor T-A -> hits !has_ancestor(second, first) false!
                                let mut rev_steps = steps.as_slice().to_vec();
                                rev_steps.reverse();
                                prop_assert!(
                                    validate_concurrent_write_workdirs(
                                        rev_steps.as_slice(),
                                        CliExecutionMode::WorkspaceWrite,
                                        Capacity::const_new::<2>(),
                                    )
                                    .is_ok()
                                );
                            }
                        }
                    }
                }
            }
        }

        #[test]
        fn resume_covers_verification_context_fallback_and_path_guards(_dummy in 0u8..=4u8) {
            // started_session_and_workflow non-SessionStarted -> None
            let non_start = Fact::SessionCancelled {
                session: SessionId::const_new::<1>(),
                causes: Vec::new(),
            };
            prop_assert!(started_session_and_workflow(&non_start).is_none());

            // LockedOpenError Display + From<StoreError> + From<AppError>
            let lo_store = LockedOpenError::from(StoreError::LockHeld);
            let lo_app = LockedOpenError::from(AppError::MissingConfig("x"));
            prop_assert!(!lo_store.to_string().is_empty());
            prop_assert!(!lo_app.to_string().is_empty());

            // validate_initial_context_for_store ok and ID-exhausted error
            if let Ok(ctx0) = Context::try_new(vec!["init".to_owned()]) {
                let empty_cs = ContextStore::new();
                prop_assert!(validate_initial_context_for_store(&empty_cs, &ctx0).is_ok());
                let mut full_cs = ContextStore::with_start_id(
                    ContextId::const_new::<9_223_372_036_854_775_807>(),
                );
                prop_assert!(full_cs.intern(Context::empty()).is_ok());
                prop_assert!(validate_initial_context_for_store(&full_cs, &ctx0).is_err());
            }

            if let Ok(tmp) = PropPlanDir::new() {
                // reject_parent_traversal_through_missing_dir: leading "..", existing dir/.., missing dir/..
                if let Ok(sd) = StateDirPath::try_new(tmp.0.to_string_lossy().into_owned()) {
                    prop_assert!(reject_parent_traversal_through_missing_dir(&sd, Path::new("../ok")).is_ok());
                    prop_assert!(reject_parent_traversal_through_missing_dir(&sd, &tmp.0.join("..")).is_ok());
                    prop_assert!(
                        reject_parent_traversal_through_missing_dir(&sd, &tmp.0.join("missing/..")).is_err()
                    );
                }

                // verify_snapshot_contexts_present across all Fact variants + missing context
                if let (Ok(e1), Ok(sub_wf)) = (
                    EventId::try_new(1, 1),
                    symbiote_atlas::sequence(vec![CapabilityId::const_new::<1>()]),
                ) {
                    let sid = SessionId::const_new::<1>();
                    let ctx1 = ContextId::const_new::<1>();
                    let tr1 = TransitionId::const_new::<1>();
                    let tag1 = GuardTag::const_new::<1>();
                    let tok = KernelToken::new(e1, ctx1, tag1);
                    let rev1 = RevisionId::const_new::<1>();
                    let job = JobId::const_new::<1>();
                    let child_scope = ScopeInstanceId::const_new::<2>();
                    let mut present_store = ContextStore::new();
                    let _ = present_store.intern(Context::empty());
                    let all_ctx_facts = vec![
                        Fact::SessionStarted {
                            session: sid,
                            workflow: sub_wf,
                            initial_context_id: ctx1,
                            entry_outcome: tag1,
                            run_salt: None,
                            causes: Vec::new(),
                        },
                        Fact::SessionCompleted { session: sid, head_context_id: ctx1, causes: Vec::new() },
                        Fact::ContextUpdated {
                            session: sid,
                            previous_head: ctx1,
                            context_id: ctx1,
                            causes: Vec::new(),
                        },
                        Fact::JobCreated {
                            scope: ROOT_SCOPE_ID,
                            revision: rev1,
                            job,
                            transition: tr1,
                            input_tokens: vec![(PortKind::Dependency, tok)],
                            causes: Vec::new(),
                        },
                        Fact::CompositeEntered {
                            parent_scope: ROOT_SCOPE_ID,
                            parent_revision: rev1,
                            child_scope,
                            transition: tr1,
                            consumed_tokens: vec![tok],
                            entry_context_id: ctx1,
                            entry_outcome: tag1,
                            causes: Vec::new(),
                        },
                        Fact::CompositeEntryRejected {
                            parent_scope: ROOT_SCOPE_ID,
                            parent_revision: rev1,
                            transition: tr1,
                            consumed_tokens: vec![tok],
                            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            causes: Vec::new(),
                        },
                        Fact::CompositeExited {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope,
                            exit_token: tok,
                            causes: Vec::new(),
                        },
                        Fact::JobSucceeded {
                            job,
                            outcome: tag1,
                            output_context_id: ctx1,
                            proposed_expansion: None,
                            causes: Vec::new(),
                        },
                        Fact::SessionCancelled { session: sid, causes: Vec::new() },
                    ];
                    let mut accepted_list = Vec::new();
                    for fact in all_ctx_facts {
                        let mut l = EventLog::new();
                        if let Ok(a) = l.admit(Proposal::new(e1, fact), |_, _| Ok::<(), ()>(())) {
                            accepted_list.push(a);
                        }
                    }
                    prop_assert!(verify_snapshot_contexts_present(&accepted_list, &present_store).is_ok());
                    prop_assert!(verify_snapshot_contexts_present(&accepted_list, &ContextStore::new()).is_err());

                    // replay_with_context_fallback: non-context kernel error (SessionCancelled without SessionStarted)
                    let mut bad_l = EventLog::new();
                    if let Ok(bad_a) = bad_l.admit(
                        Proposal::new(e1, Fact::SessionCancelled { session: sid, causes: Vec::new() }),
                        |_, _| Ok::<(), ()>(()),
                    ) {
                        prop_assert!(
                            replay_with_context_fallback(
                                std::slice::from_ref(&bad_a),
                                ContextStore::new(),
                                crate::status::ContextLogTailHealth::Clean,
                            )
                            .is_err()
                        );
                        // build_validated_resume_state with Present + bad accepted (line 260),
                        // Missing + bad accepted, Unreadable(UnsupportedFormatVersion), and Unreadable(Io)
                        if let Ok(persist) = SessionPersistence::open_readonly(&tmp.0) {
                            let bad_snap_p = EventLogSnapshot { accepted: vec![bad_a.clone()], rejected: Vec::new() };
                            prop_assert!(
                                build_validated_resume_state(
                                    persist,
                                    bad_snap_p,
                                    crate::status::EventLogTailHealth::Clean,
                                    symbiote_runtime::LogDigestStatus::Verified,
                                    LoadedContextLog::Present(
                                        ContextStore::new(),
                                        crate::status::ContextLogTailHealth::Clean,
                                        symbiote_runtime::LogDigestStatus::Verified,
                                    ),
                                )
                                .is_err()
                            );
                        }
                        if let Ok(persist) = SessionPersistence::open_readonly(&tmp.0) {
                            let bad_snap_m = EventLogSnapshot { accepted: vec![bad_a.clone()], rejected: Vec::new() };
                            prop_assert!(
                                build_validated_resume_state(
                                    persist,
                                    bad_snap_m,
                                    crate::status::EventLogTailHealth::Clean,
                                    symbiote_runtime::LogDigestStatus::Verified,
                                    LoadedContextLog::Missing,
                                )
                                .is_err()
                            );
                        }
                        let v99_dir = tmp.0.join("v99_ctx");
                        prop_assert!(fs::create_dir_all(&v99_dir).is_ok());
                        let v99_line = "{\"format_version\":99,\"context_id\":1,\"items\":[]}\n";
                        prop_assert!(fs::write(v99_dir.join("contexts.jsonl"), v99_line).is_ok());
                        if let Err(unsup) = symbiote_runtime::FileContextLog::<String>::load_readonly(&v99_dir)
                            && let Ok(persist) = SessionPersistence::open_readonly(&tmp.0)
                        {
                            prop_assert!(
                                build_validated_resume_state(
                                    persist,
                                    EventLogSnapshot::default(),
                                    crate::status::EventLogTailHealth::Clean,
                                    symbiote_runtime::LogDigestStatus::Verified,
                                    LoadedContextLog::Unreadable(unsup),
                                )
                                .is_err()
                            );
                        }
                        if let Ok(persist) = SessionPersistence::open_readonly(&tmp.0) {
                            let io_st = StoreError::Io {
                                op: StoreIoOp::OpenFile,
                                kind: StoreIoErrorKind::PermissionDenied,
                            };
                            let bad_snap = EventLogSnapshot { accepted: vec![bad_a.clone()], rejected: Vec::new() };
                            prop_assert!(
                                build_validated_resume_state(
                                    persist,
                                    bad_snap,
                                    crate::status::EventLogTailHealth::Clean,
                                    symbiote_runtime::LogDigestStatus::Verified,
                                    LoadedContextLog::Unreadable(io_st),
                                )
                                .is_err()
                            );
                        }
                        // replay_with_context_fallback with non-monotonic JobSucceeded context (line 217)!
                        if let (Ok(e2), Ok(e3), Ok(e4), Ok(e5), Ok(e6), Ok(c_init), Ok(sub_w)) = (
                            EventId::try_new(1, 2),
                            EventId::try_new(1, 3),
                            EventId::try_new(1, 4),
                            EventId::try_new(1, 5),
                            EventId::try_new(1, 6),
                            Context::try_new(vec!["keep-me".to_owned()]),
                            symbiote_atlas::sequence(vec![CapabilityId::const_new::<1>()]),
                        ) {
                            let mut cs_nm = ContextStore::new();
                            if let (Ok(cid_init), Ok(cid_empty)) =
                                (cs_nm.intern(c_init), cs_nm.intern(Context::empty()))
                            {
                                let mut st_nm = ExecutionState::new();
                                drop(st_nm.apply(Proposal::new(
                                    e1,
                                    symbiote_kernel::Command::StartSession {
                                        session: sid,
                                        workflow: sub_w,
                                        initial_context_id: cid_init,
                                        entry_outcome: tag1,
                                        run_salt: None,
                                    },
                                )));
                                drop(st_nm.apply(Proposal::new(
                                    e2,
                                    symbiote_kernel::Command::CreateJob {
                                        scope: ROOT_SCOPE_ID,
                                        transition: tr1,
                                        job,
                                        selected_indices: vec![0],
                                    },
                                )));
                                drop(st_nm.apply(Proposal::new(
                                    e3,
                                    symbiote_kernel::Command::SubmitJob {
                                        job,
                                        deadline_epoch_ms: None,
                                        producer_descriptor_id: None,
                                    },
                                )));
                                drop(st_nm.apply(Proposal::new(
                                    e4,
                                    symbiote_kernel::Command::MarkRunning { job },
                                )));
                                drop(st_nm.apply(Proposal::new(
                                    e5,
                                    symbiote_kernel::Command::ReportSuccess {
                                        job,
                                        outcome: tag1,
                                        output_context_id: cid_empty,
                                        proposed_expansion: None,
                                    },
                                )));
                                let _ = e6;
                                let nm_res = replay_with_context_fallback(
                                    st_nm.view().event_log().accepted(),
                                    cs_nm,
                                    crate::status::ContextLogTailHealth::Clean,
                                );
                                prop_assert!(nm_res.is_ok());

                                // replay_with_context_fallback where replay_with_contexts fails on event 1 (MissingContext)
                                // AND fallback replay fails on event 2 (duplicate SessionStarted) -> line 217!
                                let mut combined = st_nm.view().event_log().accepted()[..1].to_vec();
                                let mut dup_log = EventLog::new();
                                if let Ok(dup_start) = dup_log.admit(
                                    Proposal::new(
                                        e6,
                                        st_nm.view().event_log().accepted()[0].payload().clone(),
                                    ),
                                    |_, _| Ok::<(), ()>(()),
                                ) {
                                    combined.push(dup_start);
                                    prop_assert!(
                                        replay_with_context_fallback(
                                            &combined,
                                            ContextStore::new(),
                                            crate::status::ContextLogTailHealth::Clean,
                                        )
                                        .is_err()
                                    );
                                }
                            }
                        }
                    }

                    // restore_rejected_ids conflict tested below against accepted e1 in st1
                }

                // verify_resumed_plan & validate_resume_event_snapshot error paths
                let y1 = "tasks:\n- id: T-1\n  title: One\n  status: pending\n";
                let y2 = "tasks:\n- id: T-1\n  title: One\n  status: pending\n- id: T-2\n  title: Two\n  status: pending\n";
                let p1 = tmp.0.join("p1.yaml");
                let p2 = tmp.0.join("p2.yaml");
                prop_assert!(fs::write(&p1, y1).is_ok());
                prop_assert!(fs::write(&p2, y2).is_ok());
                if let (Ok(pp1), Ok(pp2), Ok(sd)) = (
                    PlanPath::try_new(p1.to_string_lossy().into_owned()),
                    PlanPath::try_new(p2.to_string_lossy().into_owned()),
                    StateDirPath::try_new(tmp.0.to_string_lossy().into_owned()),
                ) && let (Ok(c1), Ok(c2)) = (
                    load_and_compile_plan(&pp1, PlanFilterMode::Runnable),
                    load_and_compile_plan(&pp2, PlanFilterMode::Runnable),
                ) && let Ok((_, steps1, base1)) =
                    super::super::build_plan_router_with_base(&pp1, &c1, ExecutionMode::Execute)
                {
                    let opts1 = RunPlanOptions {
                        plan_path: pp1,
                        provider: CliProviderChoice::Codex,
                        model: None,
                        worker_mode: CliExecutionMode::ReadOnly,
                        catalog: CatalogMode::None,
                        filter: PlanFilterMode::Runnable,
                        capacity: PlanCapacity::Default,
                        state_dir: Some(sd.clone()),
                        resume: ResumeMode::Resume,
                        execution_mode: ExecutionMode::Execute,
                        format: OutputFormat::Json,
                        max_ticks: MaxTicks::const_new::<64>(),
                        poll_ms: PollIntervalMs::const_new::<10>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<10>(),
                        task_timeout: None,
                        liveness_timeout_secs: None,
                        env_passthrough: crate::cli::CliEnvPassthrough::default(),
                        build_cache: SharedBuildCacheMode::Disabled,
                        gate_config: None,
                    };
                    let exp1 = super::super::build_persisted_plan_bindings(
                        &c1,
                        &steps1,
                        &opts1,
                        Capacity::const_new::<1>(),
                        &base1,
                    );

                    // Empty snapshot & invalid accepted snapshot -> validate_resume_event_snapshot error (lines 413-414, 422)
                    prop_assert!(
                        validate_resume_event_snapshot(
                            &sd,
                            &tmp.0,
                            &EventLogSnapshot::default(),
                            &c1,
                            steps1.as_slice(),
                            &exp1,
                            PlanCapacity::Default,
                        )
                        .is_err()
                    );
                    if let Ok(ebad) = EventId::try_new(1, 1) {
                        let mut bl = EventLog::new();
                        if let Ok(ba) = bl.admit(
                            Proposal::new(
                                ebad,
                                Fact::SessionCancelled {
                                    session: SessionId::const_new::<1>(),
                                    causes: Vec::new(),
                                },
                            ),
                            |_, _| Ok::<(), ()>(()),
                        ) {
                            let bad_ev_snap = EventLogSnapshot { accepted: vec![ba], rejected: Vec::new() };
                            prop_assert!(
                                validate_resume_event_snapshot(
                                    &sd,
                                    &tmp.0,
                                    &bad_ev_snap,
                                    &c1,
                                    steps1.as_slice(),
                                    &exp1,
                                    PlanCapacity::Default,
                                )
                                .is_err()
                            );
                        }
                    }

                    // Unstarted view -> verify_resumed_plan error (line 50)
                    let empty_state = ExecutionState::new();
                    prop_assert!(
                        verify_resumed_plan(
                            &tmp.0,
                            empty_state.view(),
                            &c1,
                            steps1.as_slice(),
                            &exp1,
                            PlanCapacity::Default, None,
                        )
                        .is_err()
                    );

                    // Started with c1 workflow, verify against c2 -> workflow mismatch (line 56)
                    if let Ok(e1) = EventId::try_new(1, 1) {
                        let mut st1 = ExecutionState::new();
                        drop(st1.apply(Proposal::new(
                            e1,
                            symbiote_kernel::Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: c1.workflow().clone(),
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        )));
                        // restore_rejected_ids conflict against accepted e1 (both direct & via validate_resume_event_snapshot line 422!)
                        let conflict_snap = EventLogSnapshot {
                            accepted: st1.view().event_log().accepted().to_vec(),
                            rejected: vec![e1],
                        };
                        prop_assert!(
                            validate_resume_event_snapshot(
                                &sd,
                                &tmp.0,
                                &conflict_snap,
                                &c1,
                                steps1.as_slice(),
                                &exp1,
                                PlanCapacity::Default,
                            )
                            .is_err()
                        );
                        prop_assert!(restore_rejected_ids(&mut st1, &[e1]).is_err());
                        prop_assert!(
                            verify_resumed_plan(
                                &tmp.0,
                                st1.view(),
                                &c2,
                                steps1.as_slice(),
                                &exp1,
                                PlanCapacity::Default, None,
                            )
                            .is_err()
                        );
                        // Missing plan_bindings.json -> line 61
                        prop_assert!(
                            verify_resumed_plan(
                                &tmp.0,
                                st1.view(),
                                &c1,
                                steps1.as_slice(),
                                &exp1,
                                PlanCapacity::Default, None,
                            )
                            .is_err()
                        );
                        // Persisted plan_bindings with mismatched capacity -> line 66
                        prop_assert!(super::super::save_plan_bindings(&tmp.0, &exp1).is_ok());
                        prop_assert!(
                            verify_resumed_plan(
                                &tmp.0,
                                st1.view(),
                                &c1,
                                steps1.as_slice(),
                                &exp1,
                                PlanCapacity::Explicit(Capacity::const_new::<2>()), None,
                            )
                            .is_err()
                        );
                        // Persisted filter mismatch (branch 73) & bindings mismatch (branch 74)
                        let mut exp_diff_filter = exp1.clone();
                        exp_diff_filter.filter = PlanFilterMode::All;
                        prop_assert!(
                            verify_resumed_plan(
                                &tmp.0,
                                st1.view(),
                                &c1,
                                steps1.as_slice(),
                                &exp_diff_filter,
                                PlanCapacity::Default, None,
                            )
                            .is_err()
                        );
                        let mut exp_diff_bindings = exp1;
                        exp_diff_bindings.bindings.clear();
                        prop_assert!(
                            verify_resumed_plan(
                                &tmp.0,
                                st1.view(),
                                &c1,
                                steps1.as_slice(),
                                &exp_diff_bindings,
                                PlanCapacity::Default, None,
                            )
                            .is_err()
                        );
                    }
                }
            }
        }
    }
}

mod complete_bindings {
    use std::collections::BTreeMap;

    use symbiote_adapter_cli::{
        CliExecutionMode, CommandArgs, OperationalEnvVarName, ProgramName, SecretEnvVarName,
        SharedBuildCacheMode, WorkingDir,
    };
    use symbiote_adapter_llm::ModelName;
    use symbiote_kernel::{CapabilityId, ExecutionState, ROOT_SCOPE_ID, ScopeInstanceId};
    use symbiote_petri::TransitionId;
    use symbiote_plan::{CompileMode, MaxTaskTries, PlanStepKind};
    use symbiote_scheduler::Capacity;

    use super::*;
    use crate::cli::{
        CatalogMode, CliEnvPassthrough, CliProviderChoice, ExecutionMode, PlanCapacity,
        PlanFilterMode, PlanPath,
    };
    use crate::plan_runner::bindings::{
        LegacySessionRunConfig, MAX_PLAN_BINDINGS_BYTES, PLAN_BINDINGS_FILE_NAME,
        PersistedPlanBinding, PersistedPlanBindings, PersistedRunConfig, PlanBindingsSaveOps,
        SerializedPlanBindings, SessionRunConfig, build_persisted_plan_bindings_with_gates,
        decode_plan_bindings_bytes, load_status_plan, read_bounded_plan_bindings,
        remove_owned_plan_file_for_check, remove_plan_file_ignoring_not_found_with,
        remove_temp_plan_after_link_with_checks, rollback_owned_plan_file_with_sync,
        save_plan_bindings_bytes_with_anchor_and_ops, save_plan_bindings_bytes_with_ops,
        save_plan_bindings_with_dir_sync, verify_published_plan_target_with_recovery,
        verify_temp_plan_file_with_recovery, write_and_sync_plan_file,
    };
    use crate::plan_runner::gates::{
        GateCliConfig, GateCommandLine, GateCommandSpec, GateSpecSource, PersistedGateLoopConfig,
    };
    use crate::plan_runner::platform::{PlanDirAnchor, PlanFileIdentity, PlanPathIdentityCheck};
    use crate::plan_runner::routing::build_plan_router_with_gates;
    use crate::plan_runner::types::load_and_compile_plan_with_mode;
    use crate::session::AppError;

    struct PropFailBindingsReader;

    impl io::Read for PropFailBindingsReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("simulated bindings read err"))
        }
    }

    fn fail_encode(_: &PersistedPlanBindings) -> serde_json::Result<Vec<u8>> {
        Err(<serde_json::Error as serde::ser::Error>::custom("encode boom"))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches SerializedPlanBindings::try_encode_with encoder callback signature"
    )]
    fn huge_encode(_: &PersistedPlanBindings) -> serde_json::Result<Vec<u8>> {
        Ok(vec![b' '; MAX_PLAN_BINDINGS_BYTES + 1])
    }

    fn prop_remove_file(p: &Path) -> io::Result<()> {
        fs::remove_file(p)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn run_config_structural_match_legacy_projection_and_codec_bounds(
            cap_a in 1u16..=4u16,
            has_model in any::<bool>(),
        ) {
            if let (Ok(wd1), Ok(wd2), Ok(op_v), Ok(sec_v), Ok(m1), Ok(prog), Some(cap)) = (
                WorkingDir::try_new("/workspace/a".to_owned()),
                WorkingDir::try_new("/workspace/b".to_owned()),
                OperationalEnvVarName::try_new("RUST_LOG".to_owned()),
                SecretEnvVarName::try_new("API_TOKEN".to_owned()),
                ModelName::try_new("gpt-5".to_owned()),
                ProgramName::try_new("true".to_owned()),
                Capacity::try_from_usize(usize::from(cap_a)),
            ) {
                let gate_cfg = PersistedGateLoopConfig {
                    max_tries: MaxTaskTries::const_new::<2>(),
                    gate_spec_digest: None,
                    default_gates: vec![GateCommandSpec {
                        fails_before_work: false, program: prog,
                        args: CommandArgs::default(),
                        timeout_secs: None,
                    }],
                    task_gates: BTreeMap::new(),
                };
                let base_cfg = SessionRunConfig {
                    worker_mode: CliExecutionMode::ReadOnly,
                    catalog: CatalogMode::None,
                    provider: CliProviderChoice::Codex,
                    model: if has_model { Some(m1.clone()) } else { None },
                    base_dir: wd1.clone(),
                    capacity: cap,
                    task_timeout: symbiote::TaskTimeout::DEFAULT,
                    pass_env: vec![op_v],
                    pass_secret_env: vec![sec_v],
                    gate_loop: Some(gate_cfg),
                };
                prop_assert!(base_cfg.verify_structural_match(&base_cfg).is_ok());

                // Every individual field mismatch arm in verify_structural_match
                let mut diff_cap = base_cfg.clone();
                diff_cap.capacity = Capacity::const_new::<8>();
                prop_assert!(base_cfg.verify_structural_match(&diff_cap).is_err());

                let mut diff_wm = base_cfg.clone();
                diff_wm.worker_mode = CliExecutionMode::WorkspaceWrite;
                prop_assert!(base_cfg.verify_structural_match(&diff_wm).is_err());

                let mut diff_cat = base_cfg.clone();
                diff_cat.catalog = CatalogMode::Starter;
                prop_assert!(base_cfg.verify_structural_match(&diff_cat).is_err());

                let mut diff_prov = base_cfg.clone();
                diff_prov.provider = CliProviderChoice::Agy;
                prop_assert!(base_cfg.verify_structural_match(&diff_prov).is_err());

                let mut diff_model = base_cfg.clone();
                diff_model.model = if has_model { None } else { Some(m1.clone()) };
                prop_assert!(base_cfg.verify_structural_match(&diff_model).is_err());

                let mut diff_pe = base_cfg.clone();
                diff_pe.pass_env.clear();
                prop_assert!(base_cfg.verify_structural_match(&diff_pe).is_err());

                let mut diff_pse = base_cfg.clone();
                diff_pse.pass_secret_env.clear();
                prop_assert!(base_cfg.verify_structural_match(&diff_pse).is_err());

                let mut diff_gl = base_cfg.clone();
                diff_gl.gate_loop = None;
                prop_assert!(base_cfg.verify_structural_match(&diff_gl).is_err());

                let mut diff_bd = base_cfg.clone();
                diff_bd.base_dir = wd2;
                prop_assert!(base_cfg.verify_structural_match(&diff_bd).is_err());

                // LegacySessionRunConfig::project_for_resume branches
                let mut expected_no_gate = base_cfg.clone();
                expected_no_gate.gate_loop = None;
                let legacy_with_prov = PersistedRunConfig::Legacy(LegacySessionRunConfig {
                    worker_mode: expected_no_gate.worker_mode,
                    catalog: expected_no_gate.catalog,
                    provider: Some(expected_no_gate.provider),
                    model: expected_no_gate.model.clone(),
                    base_dir: Some(wd1),
                    capacity: cap,
                    task_timeout: symbiote::TaskTimeout::DEFAULT,
                    pass_env: expected_no_gate.pass_env.clone(),
                    pass_secret_env: expected_no_gate.pass_secret_env.clone(),
                });
                prop_assert_eq!(legacy_with_prov.capacity(), cap);
                prop_assert!(
                    legacy_with_prov
                        .resolve_for_resume(&expected_no_gate, PlanCapacity::Default, None, &[])
                        .is_ok()
                );

                // Legacy without base_dir: Task with absolute path + Fork with None/Some(abs) -> ok; Task with relative -> err
                let legacy_no_base = PersistedRunConfig::Legacy(LegacySessionRunConfig {
                    worker_mode: expected_no_gate.worker_mode,
                    catalog: expected_no_gate.catalog,
                    provider: None,
                    model: expected_no_gate.model.clone(),
                    base_dir: None,
                    capacity: cap,
                    task_timeout: symbiote::TaskTimeout::DEFAULT,
                    pass_env: expected_no_gate.pass_env.clone(),
                    pass_secret_env: expected_no_gate.pass_secret_env.clone(),
                });
                let abs_bindings = vec![
                    PersistedPlanBinding {
                        capability_id: CapabilityId::const_new::<1001>(),
                        transition_id: TransitionId::const_new::<1>(),
                        kind: PlanStepKind::Task,
                        task_id: Some("T-1".to_owned()),
                        title: Some("One".to_owned()),
                        description: None,
                        git_branch: None,
                        working_dir: Some("/abs/work".to_owned()),
                        try_number: None,
                        max_tries: None,
                    },
                    PersistedPlanBinding {
                        capability_id: CapabilityId::const_new::<1>(),
                        transition_id: TransitionId::const_new::<2>(),
                        kind: PlanStepKind::PlanFork,
                        task_id: None,
                        title: None,
                        description: None,
                        git_branch: None,
                        working_dir: Some("/abs/fork".to_owned()),
                        try_number: None,
                        max_tries: None,
                    },
                    PersistedPlanBinding {
                        capability_id: CapabilityId::const_new::<2>(),
                        transition_id: TransitionId::const_new::<3>(),
                        kind: PlanStepKind::PlanJoin,
                        task_id: None,
                        title: None,
                        description: None,
                        git_branch: None,
                        working_dir: None,
                        try_number: None,
                        max_tries: None,
                    },
                ];
                prop_assert!(
                    legacy_no_base
                        .resolve_for_resume(&expected_no_gate, PlanCapacity::Default, None, &abs_bindings)
                        .is_ok()
                );
                let rel_bindings = vec![PersistedPlanBinding {
                    capability_id: CapabilityId::const_new::<1001>(),
                    transition_id: TransitionId::const_new::<1>(),
                    kind: PlanStepKind::Task,
                    task_id: Some("T-1".to_owned()),
                    title: Some("One".to_owned()),
                    description: None,
                    git_branch: None,
                    working_dir: Some("rel/work".to_owned()),
                    try_number: None,
                    max_tries: None,
                }];
                prop_assert!(
                    legacy_no_base
                        .resolve_for_resume(&expected_no_gate, PlanCapacity::Default, None, &rel_bindings)
                        .is_err()
                );
            }

            // decode_plan_bindings_bytes error paths + read_bounded_plan_bindings
            let fake_path = Path::new("/tmp/plan_bindings.json");
            let too_many_op: Vec<String> = (0..70).map(|i| format!("\"OP_{i}\"")).collect();
            let too_many_sec: Vec<String> = (0..40).map(|i| format!("\"SEC_{i}\"")).collect();
            let bad_payloads = vec![
                b"{not json".to_vec(),
                b"{\"format_version\":99}".to_vec(),
                b"{\"format_version\":\"bad\"}".to_vec(),
                b"{\"format_version\":2}".to_vec(),
                b"{\"format_version\":2,\"filter\":\"runnable\",\"bindings\":[]}".to_vec(),
                b"{\"format_version\":2,\"filter\":\"runnable\",\"capacity\":999,\"bindings\":[]}".to_vec(),
                format!(
                    "{{\"format_version\":2,\"filter\":\"runnable\",\"capacity\":1,\"pass_env\":[{}],\"bindings\":[]}}",
                    too_many_op.join(",")
                )
                .into_bytes(),
                format!(
                    "{{\"format_version\":2,\"filter\":\"runnable\",\"capacity\":1,\"pass_secret_env\":[{}],\"bindings\":[]}}",
                    too_many_sec.join(",")
                )
                .into_bytes(),
                b"{\"format_version\":2,\"filter\":\"runnable\",\"capacity\":1,\"gate_loop\":{\"max_tries\":2},\"bindings\":[]}".to_vec(),
            ];
            for payload in bad_payloads {
                prop_assert!(decode_plan_bindings_bytes(&payload, fake_path).is_err());
            }
            // Legacy v0 without capacity -> defaults to Capacity(1)
            let v0_ok = decode_plan_bindings_bytes(
                b"{\"filter\":\"runnable\",\"bindings\":[]}",
                fake_path,
            );
            prop_assert!(v0_ok.is_ok_and(|d| d.run_config.capacity() == Capacity::const_new::<1>()));

            // read_bounded_plan_bindings IO error + oversized
            prop_assert!(read_bounded_plan_bindings(&mut PropFailBindingsReader, fake_path).is_err());
            let mut huge_slice: &[u8] = &vec![b' '; MAX_PLAN_BINDINGS_BYTES + 1];
            prop_assert!(read_bounded_plan_bindings(&mut huge_slice, fake_path).is_err());

            // remove_plan_file_ignoring_not_found_with all 3 arms
            prop_assert!(remove_plan_file_ignoring_not_found_with(fake_path, |_| Ok(())).is_ok());
            let nf_res = remove_plan_file_ignoring_not_found_with(fake_path, |_| {
                Err(io::Error::from(io::ErrorKind::NotFound))
            });
            prop_assert!(nf_res.is_ok());
            let perm_res = remove_plan_file_ignoring_not_found_with(fake_path, |_| {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            });
            prop_assert!(perm_res.is_err());
        }

        #[cfg(unix)]
        #[test]
        fn bindings_save_publish_rollback_and_load_status_cover_every_error_branch(
            _dummy in 0u8..=3u8,
        ) {
            if let Ok(tmp) = PropPlanDir::new() {
                let yaml = "tasks:\n- id: T-1\n  title: One\n  description: desc text\n  git_branch: dkubb/add/t1\n  status: pending\n";
                let plan_file = tmp.0.join("plan.yaml");
                prop_assert!(fs::write(&plan_file, yaml).is_ok());
                if let Ok(pp) = PlanPath::try_new(plan_file.to_string_lossy().into_owned())
                    && let Ok(compiled) = load_and_compile_plan_with_mode(
                        &pp,
                        PlanFilterMode::Runnable,
                        CompileMode::GateLoop(MaxTaskTries::const_new::<2>()),
                    )
                    && let Ok(g_line) = GateCommandLine::try_new("true".to_owned())
                {
                    let g_cfg = GateCliConfig {
                        source: GateSpecSource::Commands(vec![g_line]),
                        max_tries: MaxTaskTries::const_new::<2>(),
                    };
                    if let Ok((_, _, steps, base_dir, gate_policy)) = build_plan_router_with_gates(
                        &pp,
                        &compiled,
                        ExecutionMode::DryRun,
                        Some(&g_cfg),
                    ) {
                        let opts = RunPlanOptions {
                            plan_path: pp,
                            provider: CliProviderChoice::Codex,
                            model: None,
                            worker_mode: CliExecutionMode::ReadOnly,
                            catalog: CatalogMode::None,
                            filter: PlanFilterMode::Runnable,
                            capacity: PlanCapacity::Default,
                            state_dir: None,
                            resume: ResumeMode::Fresh,
                            execution_mode: ExecutionMode::Execute,
                            format: OutputFormat::Json,
                            max_ticks: MaxTicks::const_new::<32>(),
                            poll_ms: PollIntervalMs::const_new::<10>(),
                            max_blocked_polls: MaxBlockedPolls::const_new::<10>(),
                            task_timeout: None,
                            liveness_timeout_secs: None,
                            env_passthrough: CliEnvPassthrough::default(),
                            build_cache: SharedBuildCacheMode::Disabled,
                            gate_config: Some(g_cfg),
                        };
                        let persisted = build_persisted_plan_bindings_with_gates(
                            &compiled,
                            &steps,
                            &opts,
                            Capacity::const_new::<1>(),
                            &base_dir,
                            gate_policy.map(|p| p.persisted().clone()),
                        );

                        // SerializedPlanBindings::try_encode_with error & oversized
                        prop_assert!(SerializedPlanBindings::try_encode_with(&persisted, fail_encode).is_err());
                        prop_assert!(SerializedPlanBindings::try_encode_with(&persisted, huge_encode).is_err());
                        let enc_res = SerializedPlanBindings::try_encode(&persisted);
                        prop_assert!(enc_res.is_ok());

                        if let Ok(encoded) = enc_res {
                            let state = tmp.0.join("state");
                            prop_assert!(fs::create_dir_all(&state).is_ok());

                            // load_status_plan on unstarted view: missing -> legacy_default, directory -> NonRegular err,
                            // dangling symlink -> Io err, valid file -> from_bindings (with non-root is_synthetic_step!)
                            let empty_exec = ExecutionState::new();
                            let leg = load_status_plan(&state, empty_exec.view());
                            prop_assert!(leg.is_ok());
                            if let Ok(lp) = leg {
                                prop_assert!(!lp.is_synthetic_step(
                                    ScopeInstanceId::const_new::<2>(),
                                    TransitionId::const_new::<1>(),
                                    CapabilityId::const_new::<1>(),
                                ));
                            }
                            let pb_path = state.join(PLAN_BINDINGS_FILE_NAME);
                            prop_assert!(fs::create_dir(&pb_path).is_ok());
                            prop_assert!(load_status_plan(&state, empty_exec.view()).is_err());
                            drop(fs::remove_dir(&pb_path));
                            drop(std::os::unix::fs::symlink(state.join("nowhere.json"), &pb_path));
                            prop_assert!(load_status_plan(&state, empty_exec.view()).is_err());
                            drop(fs::remove_file(&pb_path));

                            // Oversized plan_bindings.json (> 4 MiB) -> read_bounded_plan_bindings error in load_plan_bindings_optional (line 1440)!
                            prop_assert!(fs::write(&pb_path, vec![b' '; MAX_PLAN_BINDINGS_BYTES + 1]).is_ok());
                            prop_assert!(load_status_plan(&state, empty_exec.view()).is_err());
                            drop(fs::remove_file(&pb_path));

                            // save_plan_bindings_with_dir_sync -> valid plan_bindings.json, missing dir (line 1281), oversized bindings (line 1295)
                            prop_assert!(
                                save_plan_bindings_with_dir_sync(&state, &persisted, PlanDirAnchor::sync_all)
                                    .is_ok()
                            );
                            let loaded_sp = load_status_plan(&state, empty_exec.view());
                            prop_assert!(loaded_sp.is_ok());
                            if let Ok(sp) = loaded_sp {
                                prop_assert!(!sp.is_synthetic_step(
                                    ROOT_SCOPE_ID,
                                    TransitionId::const_new::<999>(),
                                    CapabilityId::const_new::<999>(),
                                ));
                            }
                            drop(fs::remove_file(&pb_path));

                            let miss_dir = tmp.0.join("missing_state");
                            prop_assert!(
                                save_plan_bindings_with_dir_sync(&miss_dir, &persisted, PlanDirAnchor::sync_all)
                                    .is_err()
                            );
                            let mut huge_persisted = persisted.clone();
                            let huge_desc = "d".repeat(50_000);
                            if let Some(mut first_b) = huge_persisted.bindings.first().cloned() {
                                first_b.description = Some(huge_desc);
                                huge_persisted.bindings = vec![first_b; 100];
                                prop_assert!(
                                    save_plan_bindings_with_dir_sync(
                                        &state,
                                        &huge_persisted,
                                        PlanDirAnchor::sync_all,
                                    )
                                    .is_err()
                                );
                            }

                            // save_plan_bindings_bytes_with_ops: one concrete instantiation covering open-err, ok, and link-err!
                            let make_ops = || PlanBindingsSaveOps {
                                write_and_sync: write_and_sync_plan_file,
                                sync_dir: PlanDirAnchor::sync_all,
                                remove: prop_remove_file,
                            };
                            prop_assert!(
                                save_plan_bindings_bytes_with_ops(&miss_dir, &encoded, make_ops())
                                    .is_err()
                            );
                            prop_assert!(
                                save_plan_bindings_bytes_with_ops(&state, &encoded, make_ops())
                                    .is_ok()
                            );
                            // Target already exists -> save_plan_bindings_bytes_with_anchor_and_ops returns Err on same instantiation!
                            prop_assert!(
                                save_plan_bindings_bytes_with_ops(&state, &encoded, make_ops())
                                    .is_err()
                            );
                            drop(fs::remove_file(&pb_path));

                            // Exercise every unix helper and error arm in bindings.rs using one anchor
                            if let Ok(anchor) = PlanDirAnchor::open(&state) {
                                let probe = state.join("probe.tmp");
                                prop_assert!(fs::write(&probe, b"p").is_ok());
                                let io_err = AppError::Io { operation: "op", detail: "boom".to_owned() };
                                if let Ok(pf) = fs::File::open(&probe)
                                    && let Ok(fid) = PlanFileIdentity::from_file_with(&pf, &probe, fs::File::metadata)
                                {
                                    // remove_owned_plan_file_for_check all arms
                                    prop_assert!(
                                        remove_owned_plan_file_for_check(
                                            Ok(PlanPathIdentityCheck::Missing),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        remove_owned_plan_file_for_check(
                                            Err(io_err.clone()),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert_eq!(
                                        remove_owned_plan_file_for_check(
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Missing),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .ok(),
                                        Some(false)
                                    );
                                    prop_assert!(
                                        remove_owned_plan_file_for_check(
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Mismatch),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        remove_owned_plan_file_for_check(
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Err(io_err.clone()),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );

                                    // verify_temp_plan_file_with_recovery: lock err, Matches, Unowned, MetadataError (cleanup ok & err)
                                    anchor.arm_lock_error();
                                    prop_assert!(
                                        verify_temp_plan_file_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        verify_temp_plan_file_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                        )
                                        .is_ok()
                                    );
                                    prop_assert!(
                                        verify_temp_plan_file_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Missing),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        verify_temp_plan_file_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Err(io_err.clone()),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        verify_temp_plan_file_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Err(io_err.clone()),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Err(io::Error::other("rm fail")),
                                        )
                                        .is_err()
                                    );

                                    // verify_published_plan_target_with_recovery: lock err, Matches, Unowned, MetadataError (rb ok & err)
                                    anchor.arm_lock_error();
                                    prop_assert!(
                                        verify_published_plan_target_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                            &mut |_, _| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        verify_published_plan_target_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                            &mut |_, _| Ok(()),
                                        )
                                        .is_ok()
                                    );
                                    prop_assert!(
                                        verify_published_plan_target_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Missing),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                            &mut |_, _| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        verify_published_plan_target_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Err(io_err.clone()),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                            &mut |_, _| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        verify_published_plan_target_with_recovery(
                                            &anchor,
                                            &state,
                                            fid,
                                            Err(io_err.clone()),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            "op",
                                            &mut |_| Ok(()),
                                            &mut |_, _| Err(io_err.clone()),
                                        )
                                        .is_err()
                                    );

                                    // remove_temp_plan_after_link_with_checks: lock err, dir Missing, dir Err (rec ok & err), file Err (rec ok & err), file Ok
                                    anchor.arm_lock_error();
                                    prop_assert!(
                                        remove_temp_plan_after_link_with_checks(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        remove_temp_plan_after_link_with_checks(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Missing),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        remove_temp_plan_after_link_with_checks(
                                            &anchor,
                                            &state,
                                            fid,
                                            Err(io_err.clone()),
                                            Ok(PlanPathIdentityCheck::Matches),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        remove_temp_plan_after_link_with_checks(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Err(io_err.clone()),
                                            &probe,
                                            &mut |_| Err(io::Error::other("rm fail")),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        remove_temp_plan_after_link_with_checks(
                                            &anchor,
                                            &state,
                                            fid,
                                            Ok(PlanPathIdentityCheck::Matches),
                                            Ok(PlanPathIdentityCheck::Missing),
                                            &probe,
                                            &mut |_| Ok(()),
                                        )
                                        .is_ok()
                                    );

                                    // rollback_owned_plan_file_with_sync: lock err, removed=false, removed=true sync err
                                    anchor.arm_lock_error();
                                    prop_assert!(
                                        rollback_owned_plan_file_with_sync(
                                            &anchor,
                                            &state,
                                            fid,
                                            &probe,
                                            &mut |_| Ok(()),
                                            &mut |_, _| Ok(()),
                                        )
                                        .is_err()
                                    );
                                    prop_assert!(
                                        rollback_owned_plan_file_with_sync(
                                            &anchor,
                                            &state,
                                            fid,
                                            &probe,
                                            &mut |_| Ok(()),
                                            &mut |_, _| Err(io_err.clone()),
                                        )
                                        .is_err()
                                    );
                                    drop(fs::remove_file(&probe));
                                    prop_assert!(
                                        rollback_owned_plan_file_with_sync(
                                            &anchor,
                                            &state,
                                            fid,
                                            &probe,
                                            &mut |_| Ok(()),
                                            &mut |_, _| Ok(()),
                                        )
                                        .is_ok()
                                    );
                                }

                                // save_plan_bindings_bytes_with_anchor_and_ops:
                                // 1) write error (cleanup ok & cleanup err)
                                let write_err_ok = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: |_: &mut fs::File, _: &[u8]| {
                                            Err(io::Error::other("write fail"))
                                        },
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |p: &Path| fs::remove_file(p),
                                    },
                                );
                                prop_assert!(write_err_ok.is_err());
                                let write_err_rm = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: |_: &mut fs::File, _: &[u8]| {
                                            // Also exercise remove_owned_plan_file_with lock error (line 856)
                                            anchor.arm_lock_error();
                                            Err(io::Error::other("write fail"))
                                        },
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |_: &Path| Err(io::Error::other("rm fail")),
                                    },
                                );
                                prop_assert!(write_err_rm.is_err());
                                // Clean any leftover tmp file
                                if let Ok(entries) = fs::read_dir(&state) {
                                    for ent in entries.flatten() {
                                        drop(fs::remove_file(ent.path()));
                                    }
                                }

                                // 1b) target unlinked during remove -> verify_published_plan_target_with_recovery_locked fails before sync (line 1018)!
                                let pb_for_rm = pb_path.clone();
                                let verify_before_sync_err = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |p: &Path| {
                                            let r = fs::remove_file(p);
                                            drop(fs::remove_file(&pb_for_rm));
                                            r
                                        },
                                    },
                                );
                                prop_assert!(verify_before_sync_err.is_err());

                                // 1c) create_temp_plan_bindings_file fails when state dir is read-only (line 1107)!
                                {
                                    use std::os::unix::fs::PermissionsExt as _;
                                    drop(fs::set_permissions(&state, fs::Permissions::from_mode(0o500)));
                                    let ro_save = save_plan_bindings_bytes_with_anchor_and_ops(
                                        &state,
                                        &anchor,
                                        &encoded,
                                        |_: &Path| {},
                                        PlanBindingsSaveOps {
                                            write_and_sync: write_and_sync_plan_file,
                                            sync_dir: PlanDirAnchor::sync_all,
                                            remove: |p: &Path| fs::remove_file(p),
                                        },
                                    );
                                    drop(fs::set_permissions(&state, fs::Permissions::from_mode(0o700)));
                                    prop_assert!(ro_save.is_err());
                                }

                                // 2) lock error in before_publish
                                let lock_pub = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| anchor.arm_lock_error(),
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |p: &Path| fs::remove_file(p),
                                    },
                                );
                                prop_assert!(lock_pub.is_err());
                                if let Ok(entries) = fs::read_dir(&state) {
                                    for ent in entries.flatten() {
                                        drop(fs::remove_file(ent.path()));
                                    }
                                }

                                // 3) tmp unlinked in before_publish -> verify_temp fails
                                let unlinked_pub = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |tmp_p: &Path| drop(fs::remove_file(tmp_p)),
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |p: &Path| fs::remove_file(p),
                                    },
                                );
                                prop_assert!(unlinked_pub.is_err());

                                // 4) sync_dir fails -> rollback succeeds vs rollback fails
                                let mut sync_calls = 0usize;
                                let sync_fail_rb_ok = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: |_: &PlanDirAnchor, _: &Path| {
                                            sync_calls += 1;
                                            if sync_calls == 1 {
                                                Err(AppError::Io { operation: "sync", detail: "s1".to_owned() })
                                            } else {
                                                Ok(())
                                            }
                                        },
                                        remove: |p: &Path| fs::remove_file(p),
                                    },
                                );
                                prop_assert!(sync_fail_rb_ok.is_err());
                                let sync_fail_rb_err = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: |_: &PlanDirAnchor, _: &Path| {
                                            Err(AppError::Io { operation: "sync", detail: "always".to_owned() })
                                        },
                                        remove: |p: &Path| fs::remove_file(p),
                                    },
                                );
                                prop_assert!(sync_fail_rb_err.is_err());

                                // 5) (Ok, Err(unlink_err)) -> rollback ok vs rollback err
                                let mut rm_calls = 0usize;
                                let unlink_fail_rb_ok = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |p: &Path| {
                                            rm_calls += 1;
                                            if rm_calls == 1 {
                                                Err(io::Error::other("unlink tmp fail"))
                                            } else {
                                                fs::remove_file(p)
                                            }
                                        },
                                    },
                                );
                                prop_assert!(unlink_fail_rb_ok.is_err());
                                let unlink_fail_rb_err = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |_: &Path| Err(io::Error::other("always rm fail")),
                                    },
                                );
                                prop_assert!(unlink_fail_rb_err.is_err());
                                if let Ok(entries) = fs::read_dir(&state) {
                                    for ent in entries.flatten() {
                                        drop(fs::remove_file(ent.path()));
                                    }
                                }

                                // 6) (Err(link_err), Ok) & (Err(link_err), Err(unlink_err)) when target pre-exists
                                prop_assert!(fs::write(&pb_path, b"existing").is_ok());
                                let link_err_ok = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |p: &Path| fs::remove_file(p),
                                    },
                                );
                                prop_assert!(link_err_ok.is_err());
                                let link_err_rm = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |_: &Path| Err(io::Error::other("rm fail")),
                                    },
                                );
                                prop_assert!(link_err_rm.is_err());
                                if let Ok(entries) = fs::read_dir(&state) {
                                    for ent in entries.flatten() {
                                        drop(fs::remove_file(ent.path()));
                                    }
                                }

                                // 7) PublishedPlanBindings::rollback_with error mapping
                                let pub_ok = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |p: &Path| fs::remove_file(p),
                                    },
                                );
                                if let Ok(published) = pub_ok {
                                    prop_assert!(
                                        published
                                            .rollback_with(
                                                &anchor,
                                                &mut |_: &Path| Err(io::Error::other("rb rm fail")),
                                                &mut PlanDirAnchor::sync_all,
                                            )
                                            .is_err()
                                    );
                                }
                                drop(fs::remove_file(&pb_path));

                                // 8) dir_anchor.ensure_matches error when state dir is removed!
                                drop(fs::remove_dir_all(&state));
                                let dir_gone = save_plan_bindings_bytes_with_anchor_and_ops(
                                    &state,
                                    &anchor,
                                    &encoded,
                                    |_: &Path| {},
                                    PlanBindingsSaveOps {
                                        write_and_sync: write_and_sync_plan_file,
                                        sync_dir: PlanDirAnchor::sync_all,
                                        remove: |p: &Path| fs::remove_file(p),
                                    },
                                );
                                prop_assert!(dir_gone.is_err());
                            }
                        }
                    }
                }
            }
        }
    }
}

mod complete_execution_and_runner {
    use core::sync::atomic::{AtomicBool, Ordering};
    use core::time::Duration;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::Arc;

    use symbiote_adapter_cli::{
        CliExecutionMode, CommandSpec, ExitCode, FakeProcessRunner, ProcessError, ProcessExit,
        ProcessOutput, ProcessSpawner, SharedBuildCacheMode, SpawnedProcess,
        WorkerProgressTelemetry,
    };
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{CapabilityId, ExecutionState, Fact, JobId, ROOT_SCOPE_ID, SessionId};
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };
    use symbiote_runtime::{
        ArtifactDigest, ArtifactLookup, ArtifactStore, ArtifactStoreError, BlockedCounts,
        Coordinator, DeterministicEnv, DrainWaitKind, DrainWaitPort, EventLogSnapshot,
        InMemoryArtifactStore, InMemoryEventLogStore, ManualClock, NoopContextSink, OsTempIdPort,
        ReportDropCause, SessionPersistence, TickMode, TickOutcome,
    };
    use symbiote_scheduler::{
        AdmissionCount, Capacity, CausalFifoRanker, CreatedJobCount, SchedulerPolicy,
    };

    use super::*;
    use crate::cli::{
        CatalogMode, CliEnvPassthrough, CliProviderChoice, ExecutionMode, PlanCapacity,
        PlanFilterMode, PlanPath, StateDirPath,
    };
    use crate::plan_runner::bindings::SerializedPlanBindings;
    use crate::plan_runner::execution::{
        BudgetStopDisposition, LoopMode, LoopProgress, PlanLoopParams, StatePersistenceMode,
        TelemetryEmissionTracker, TerminalViewOutcome, WorktreeProvenanceTracker,
        active_worktree_starts, apply_tick_outcome, catalog_for_mode, catalog_ids_for_mode,
        check_normal_in_doubt_halt, classify_admitted_jobs, classify_budget_stop,
        classify_terminal_view, has_drain_work, step_synthetic_in_doubt_recovery_dyn,
        unrecoverable_in_doubt_at_budget,
    };
    use crate::plan_runner::gates::{GateCliConfig, GateCommandLine, GateSpecSource};
    use crate::provenance::{
        DurableProvenanceIndex, GitCommitOid, WorktreeCommitSpan, record_worktree_commit_provenance,
    };
    use crate::session::{AppError, HaltKind};
    use symbiote_plan::MaxTaskTries;

    struct NeverExitHandle;

    impl SpawnedProcess for NeverExitHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }
        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    struct NeverExitSpawner;

    impl ProcessSpawner for NeverExitSpawner {
        type Handle = NeverExitHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Ok(NeverExitHandle)
        }
    }

    struct QueuePropWorker {
        reports: VecDeque<symbiote_runtime::WorkerReport<String>>,
    }

    impl symbiote_runtime::WorkerPort<String> for QueuePropWorker {
        fn dispatch(
            &mut self,
            job: symbiote_runtime::DispatchedJob<String>,
        ) -> Result<(), symbiote_runtime::WorkerError> {
            if job.job_id == JobId::const_new::<1>() {
                self.reports.push_back(symbiote_runtime::WorkerReport::Started { job: job.job_id });
                self.reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
                    job: job.job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: Vec::new(),
                    expansion: None,
                });
            }
            Ok(())
        }
        fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}
        fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.reports.pop_front()
        }
        fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.reports.pop_front()
        }
        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }
        fn acknowledge_report(&mut self, _job: JobId) {}
        fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
            None
        }
        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }
        fn job_ownership(&self, _job: JobId) -> symbiote_runtime::WorkerJobOwnership {
            symbiote_runtime::WorkerJobOwnership::Unknown
        }
        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn producer_provenance(
            &self,
            _job: &symbiote_runtime::DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }
        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }
        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::WorkerRetentionState::Clean
        }
        fn verify_session_binding(
            &self,
            _expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn session_initial_context(&self) -> Option<&Context<String>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            _expected: symbiote_runtime::SessionBinding,
            _initial_context: &Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn bind_session_with_context(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
            _initial_context: &Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }
        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    }

    struct ToggleFailArtifactStore {
        inner: InMemoryArtifactStore,
        fail_put: Arc<AtomicBool>,
    }

    impl ArtifactStore for ToggleFailArtifactStore {
        fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
            if self.fail_put.load(Ordering::Acquire) {
                return Err(ArtifactStoreError::PayloadTooLarge {
                    size: bytes.len(),
                    max_bytes: 0,
                });
            }
            self.inner.put(bytes)
        }

        fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
            self.inner.get(digest)
        }
    }

    struct PropDrainWait;

    impl DrainWaitPort for PropDrainWait {
        fn wait(&self, _kind: DrainWaitKind, _duration: Duration) {}
    }

    struct IdlePropWorker;

    impl symbiote_runtime::WorkerPort<String> for IdlePropWorker {
        fn dispatch(
            &mut self,
            _job: symbiote_runtime::DispatchedJob<String>,
        ) -> Result<(), symbiote_runtime::WorkerError> {
            Ok(())
        }
        fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}
        fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            None
        }
        fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            None
        }
        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }
        fn acknowledge_report(&mut self, _job: JobId) {}
        fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
            None
        }
        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }
        fn job_ownership(&self, _job: JobId) -> symbiote_runtime::WorkerJobOwnership {
            symbiote_runtime::WorkerJobOwnership::Unknown
        }
        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn producer_provenance(
            &self,
            _job: &symbiote_runtime::DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }
        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }
        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::WorkerRetentionState::Clean
        }
        fn verify_session_binding(
            &self,
            _expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn session_initial_context(&self) -> Option<&Context<String>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            _expected: symbiote_runtime::SessionBinding,
            _initial_context: &Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn bind_session_with_context(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
            _initial_context: &Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }
        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    }

    fn run_ports(
        opts: &RunPlanOptions,
        mut runner: FakeProcessRunner,
        interrupt: bool,
    ) -> Result<PlanExecutionOutput, AppError> {
        let flag = AtomicBool::new(interrupt);
        crate::execute_plan_with_ports(
            opts,
            crate::SyncRunnerSpawner(&mut runner),
            &ManualClock::new(),
            &OsTempIdPort::new(),
            &PropDrainWait,
            &flag,
            |_| {},
        )
    }

    fn base_plan_options(plan_path: PlanPath) -> RunPlanOptions {
        RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Codex,
            model: None,
            worker_mode: CliExecutionMode::ReadOnly,
            catalog: CatalogMode::None,
            filter: PlanFilterMode::Runnable,
            capacity: PlanCapacity::Default,
            state_dir: None,
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            format: OutputFormat::Json,
            max_ticks: MaxTicks::const_new::<128>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            env_passthrough: CliEnvPassthrough::default(),
            build_cache: SharedBuildCacheMode::Disabled,
            gate_config: None,
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn limits_the_wait_for_confirmation(attempt in 3usize..=17, poll in 1u16..=50) {
            use super::super::tests::streaming_telemetry_and_interrupt::{check_signal_drain, StopAfter};
            for mode in [CliExecutionMode::ReadOnly, CliExecutionMode::WorkspaceWrite] {
                check_signal_drain(StopAfter::Attempt(attempt, mode), poll);
            }
            check_signal_drain(StopAfter::Oversleep, poll);
            check_signal_drain(StopAfter::Output, poll);
            check_signal_drain(StopAfter::Evidence(1_550), poll);
            check_signal_drain(StopAfter::Never, poll);
        }

        #[test]
        fn saves_late_evidence_despite_newly_ready_jobs(tasks in 40usize..=60) {
            super::super::tests::streaming_telemetry_and_interrupt::check_ready_jobs(tasks);
        }

        #[test]
        fn limits_advancing_ticks_independently_of_waits(blocked in 0usize..=31) {
            super::super::tests::streaming_telemetry_and_interrupt::check_advancing_limit(blocked);
        }

        #[test]
        fn reports_transient_doubt_without_recovery_instructions(poll in 1u16..=60_000) {
            use super::super::tests::streaming_telemetry_and_interrupt::{check_transient_interrupt, StopAfter};
            check_transient_interrupt(
                StopAfter::Attempt(2, CliExecutionMode::WorkspaceWrite), poll,
                "session interrupted with jobs in doubt",
            );
            check_transient_interrupt(
                StopAfter::Never, poll,
                "session interrupted. A program may still be running for job=1 (T-1). Check that each program has stopped",
            );
        }

        #[test]
        fn leaves_explicit_policy_evidence_for_reconciliation(witness in 1u64..10000) {
            super::super::tests::execute_plan_with_spawner_and_clock::check_explicit_policy(witness);
        }

        #[test]
        fn interrupted_task_supplies_evidence_only_in_read_only_mode(
            running in any::<bool>(),
            elapsed in 1u64..1000,
        ) {
            use crate::{StatusDisposition, inspect_session_status};

            let tmp = PropPlanDir::new().expect("create directory");
            let path = tmp.0.join("plan.yaml");
            fs::write(&path, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n").expect("write plan");
            let mut opts = base_plan_options(path.to_str().expect("path").parse().expect("plan path"));
            let at = if running { "job_running" } else { "job_submitted" };
            for (mode, expected) in [
                (CliExecutionMode::ReadOnly, StatusDisposition::Active),
                (CliExecutionMode::WorkspaceWrite, StatusDisposition::InDoubt),
            ] {
                opts.worker_mode = mode;
                let dir = tmp.0.join(format!("{mode:?}"));
                let state = StateDirPath::try_new(dir.to_string_lossy().into_owned()).expect("state dir");
                opts.state_dir = Some(state.clone());
                let clock = ManualClock::new();
                let flag = AtomicBool::new(false);
                let mut drain = Vec::new();
                let result = crate::execute_plan_with_spawner_clock_and_interrupt(
                    &opts, NeverExitSpawner, &clock, &flag, |_| {},
                    |line| {
                        let event: serde_json::Value = serde_json::from_str(line).expect("progress JSON");
                        if event["event"] == at {
                            let _ = clock.advance_millis(elapsed);
                            flag.store(true, Ordering::Release);
                        }
                        if flag.load(Ordering::Acquire) {
                            drain.push(event["event"].as_str().expect("event").to_owned());
                        }
                    },
                );
                let resumability = if mode == CliExecutionMode::ReadOnly {
                    crate::InterruptResumability::Clean(crate::BudgetStopResumability::Resumable)
                } else {
                    crate::InterruptResumability::ReconcileRequired
                };
                prop_assert_eq!(result, Err(AppError::Interrupted { resumability }));
                let mut events = vec![at, "steering_applied"];
                if !running {
                    events.push("job_running");
                }
                events.extend(["job_in_doubt", "worker_telemetry"]);
                if mode == CliExecutionMode::ReadOnly {
                    events.push("retry_evidence_recorded");
                }
                events.push("interrupted");
                prop_assert_eq!(drain, events);
                let log = symbiote_runtime::FileEventLogStore::load_snapshot_readonly(state.as_str())
                    .expect("event log");
                prop_assert!(!log.accepted.iter().any(|event| matches!(
                    event.payload(), symbiote_kernel::Fact::CancelRequested { .. }
                )), "a signal must not request cancellation");
                prop_assert_eq!(inspect_session_status(&state).expect("status").disposition, expected);
            }
        }

        #[test]
        fn task_timeout_warns_once_and_stops_at_the_exact_limit(
            seconds in 1u16..=59,
            poll in 100u16..=60_000,
        ) {
            use symbiote_runtime::ClockPort as _;

            let tmp = PropPlanDir::new().expect("create directory");
            let path = tmp.0.join("plan.yaml");
            fs::write(&path, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n").expect("write plan");
            let mut opts = base_plan_options(path.to_str().expect("path").parse().expect("plan path"));
            opts.provider = CliProviderChoice::Agy;
            let hard = format!("PT{seconds}S");
            opts.task_timeout = Some(hard.parse().expect("valid limit"));
            opts.poll_ms = poll.to_string().parse().expect("poll interval");
            let waits = (u32::from(seconds) * 1_000).div_ceil(u32::from(poll));
            opts.max_blocked_polls = (waits + 1).to_string().parse().expect("poll budget");
            let clock = ManualClock::new();
            let mut warnings = Vec::new();
            let mut failures = Vec::new();
            let result = execute_plan_with_spawner_and_clock(
                &opts, NeverExitSpawner, &clock,
                |duration| { let _ = clock.advance(duration); },
                |line| {
                    let event: serde_json::Value = serde_json::from_str(line).expect("progress JSON");
                    match event["event"].as_str() {
                        Some("task_soft_limit") => warnings.push((clock.now().as_millis(), event)),
                        Some("job_failed") => failures.push((clock.now().as_millis(), event)),
                        _ => {}
                    }
                },
            );
            let exhausted = matches!(result, Err(AppError::InvalidConfig { field: "run-plan", .. }));
            prop_assert!(exhausted, "{result:?}");
            let half_ms = u64::from(seconds) * 500;
            prop_assert_eq!(warnings.len(), 3);
            prop_assert_eq!(failures.len(), 3);
            let soft = format!("PT{}S", f64::from(seconds) / 2.0);
            let diagnostic = format!("worker stopped at the hard limit (--task-timeout {hard})");
            for (i, start) in [0, half_ms * 2 + 30_000, half_ms * 4 + 150_000].into_iter().enumerate() {
                prop_assert_eq!(warnings[i].0, start + half_ms);
                prop_assert_eq!(&warnings[i].1["task_id"], "T-A");
                prop_assert_eq!(&warnings[i].1["hard_limit"], hard.as_str());
                prop_assert_eq!(&warnings[i].1["soft_limit"], soft.as_str());
                prop_assert_eq!(failures[i].0, start + half_ms * 2);
                prop_assert_eq!(&failures[i].1["reason"], "timed_out");
                prop_assert_eq!(&failures[i].1["diagnostic"], diagnostic.as_str());
            }
        }

        #[test]
        fn a_soft_limit_at_the_end_of_a_full_wait_spends_that_poll(seconds in 1u16..=59) {
            use symbiote_runtime::ClockPort as _;

            let tmp = PropPlanDir::new().expect("create directory");
            let path = tmp.0.join("plan.yaml");
            fs::write(&path, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n").expect("write plan");
            let mut opts = base_plan_options(path.to_str().expect("path").parse().expect("plan path"));
            opts.provider = CliProviderChoice::Agy;
            opts.task_timeout = Some(format!("PT{seconds}S").parse().expect("valid limit"));
            let half_ms = u64::from(seconds) * 500;
            opts.poll_ms = half_ms.to_string().parse().expect("poll interval");
            // The immediate poll and the full wait up to the soft limit spend the budget.
            opts.max_blocked_polls = "2".parse().expect("poll budget");
            let clock = ManualClock::new();
            let mut events = Vec::new();
            let result = execute_plan_with_spawner_and_clock(
                &opts, NeverExitSpawner, &clock,
                |duration| { let _ = clock.advance(duration); },
                |line| {
                    let event: serde_json::Value = serde_json::from_str(line).expect("progress JSON");
                    if matches!(event["event"].as_str(), Some("task_soft_limit" | "job_failed")) {
                        events.push((clock.now().as_millis(), event["event"].clone()));
                    }
                },
            );
            let budget_spent = matches!(result, Err(AppError::BlockedPollBudgetExceeded { .. }));
            prop_assert!(budget_spent, "{result:?}");
            prop_assert_eq!(events, [(half_ms, serde_json::json!("task_soft_limit"))]);
        }

        #[test]
        fn task_timeout_is_inherited_by_workers_and_gates_on_resume(
            seconds in 1u16..=3_599,
            legacy in any::<bool>(),
        ) {
            let tmp = PropPlanDir::new().expect("create directory");
            let path = tmp.0.join("plan.yaml");
            fs::write(&path, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n").expect("write plan");
            let state = tmp.0.join("state");
            let mut opts = base_plan_options(path.to_str().expect("path").parse().expect("plan path"));
            opts.state_dir = Some(state.to_str().expect("path").parse().expect("state directory"));
            opts.task_timeout = Some(format!("PT{seconds}S").parse().expect("valid limit"));
            opts.gate_config = Some(GateCliConfig {
                source: GateSpecSource::Commands(vec!["true".parse().expect("command")]),
                max_tries: MaxTaskTries::const_new::<2>(),
            });
            opts.max_ticks = MaxTicks::const_new::<1>();
            let stopped = run_ports(&opts, FakeProcessRunner::new(), false);
            let before_work = matches!(stopped, Err(AppError::TickBudgetExceeded { .. }));
            prop_assert!(before_work);
            let file = state.join("plan_bindings.json");
            let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&file).expect("bindings")).expect("JSON");
            prop_assert_eq!(saved["task_timeout_secs"].as_u64(), Some(u64::from(seconds)));
            if legacy {
                drop(saved.as_object_mut().expect("bindings").remove("task_timeout_secs"));
                fs::write(&file, saved.to_string()).expect("write old bindings");
            }
            opts.resume = ResumeMode::Resume;
            opts.task_timeout = None;
            let expected = if legacy { 3_600 } else { seconds };
            let prepared = super::super::prepare_plan_execution(&opts).expect("resume").expect("execute");
            let (_, _, _, routes, bindings, provider, _, _) = *prepared;
            prop_assert_eq!(bindings.run_config.task_timeout.seconds().as_u16(), expected);
            prop_assert_eq!(provider.timeout_secs.as_u16(), expected);
            prop_assert_eq!(routes.len(), 2);
            for route in routes.values() {
                prop_assert_eq!(route.commands[0].timeout_secs.map(symbiote_adapter_cli::CliTimeoutSecs::as_u16), Some(expected));
            }
            opts.task_timeout = Some(format!("PT{expected}S").parse().expect("same limit"));
            prop_assert!(super::super::prepare_plan_execution(&opts).is_ok());
            let other = if legacy { seconds } else { 3_600 };
            opts.task_timeout = Some(format!("PT{other}S").parse().expect("other limit"));
            let mismatch = matches!(super::super::prepare_plan_execution(&opts),
                Err(AppError::InvalidConfig { field: "task_timeout", .. }));
            prop_assert!(mismatch);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn runner_validation_hooks_prepare_conflicts_and_execute_with_ports(
            oid_hex in "[0-9a-f]{40}",
        ) {
            if let Ok(tmp) = PropPlanDir::new() {
                // Create a valid git worktree dir so WorktreeProvenanceTracker runs end-to-end!
                let repo_dir = tmp.0.join("repo");
                prop_assert!(fs::create_dir_all(repo_dir.join(".git")).is_ok());
                let head_content = format!("{oid_hex}\n");
                prop_assert!(fs::write(repo_dir.join(".git/HEAD"), &head_content).is_ok());
                let yaml = "\
tasks:
- id: T-1
  title: One
  status: pending
  git_worktree_path: repo
";
                let plan_file = tmp.0.join("plan.yaml");
                prop_assert!(fs::write(&plan_file, yaml).is_ok());
                if let Ok(pp) = PlanPath::try_new(plan_file.to_string_lossy().into_owned())
                    && let Ok(compiled) = load_and_compile_plan(&pp, PlanFilterMode::Runnable)
                    && let Ok((_, steps, base_dir)) =
                        super::super::build_plan_router_with_base(&pp, &compiled, ExecutionMode::Execute)
                {
                    let opts_base = base_plan_options(pp.clone());
                    let persisted = super::super::build_persisted_plan_bindings(
                        &compiled,
                        &steps,
                        &opts_base,
                        Capacity::const_new::<1>(),
                        &base_dir,
                    );
                    let encoded = SerializedPlanBindings::try_encode(&persisted);
                    prop_assert!(encoded.is_ok());

                    // 1. prepare_plan_execution conflicts & dry-run
                    let mut opts_res_dry = opts_base.clone();
                    opts_res_dry.resume = ResumeMode::Resume;
                    opts_res_dry.execution_mode = ExecutionMode::DryRun;
                    prop_assert!(run_ports(&opts_res_dry, FakeProcessRunner::new(), false).is_err());

                    let mut opts_cat_ww = opts_base.clone();
                    opts_cat_ww.catalog = CatalogMode::Starter;
                    opts_cat_ww.worker_mode = CliExecutionMode::WorkspaceWrite;
                    prop_assert!(run_ports(&opts_cat_ww, FakeProcessRunner::new(), false).is_err());

                    let mut opts_big_cap = opts_base.clone();
                    opts_big_cap.capacity = PlanCapacity::Explicit(Capacity::const_new::<100>());
                    prop_assert!(run_ports(&opts_big_cap, FakeProcessRunner::new(), false).is_err());

                    let mut opts_res_no_dir = opts_base.clone();
                    opts_res_no_dir.resume = ResumeMode::Resume;
                    opts_res_no_dir.state_dir = None;
                    prop_assert!(run_ports(&opts_res_no_dir, FakeProcessRunner::new(), false).is_err());

                    // DryRun via execute_plan_with_ports
                    let mut opts_dry = opts_base.clone();
                    opts_dry.execution_mode = ExecutionMode::DryRun;
                    let dry_out = run_ports(&opts_dry, FakeProcessRunner::new(), false);
                    let is_dry = matches!(dry_out, Ok(PlanExecutionOutput::DryRun(_)));
                    prop_assert!(is_dry);

                    // Concurrent write workdir error in prepare_plan_execution (line 721)
                    let par_yaml = "tasks:\n- id: T-A\n  title: A\n  status: pending\n- id: T-B\n  title: B\n  status: pending\n";
                    let par_file = tmp.0.join("par.yaml");
                    prop_assert!(fs::write(&par_file, par_yaml).is_ok());
                    if let Ok(par_pp) = PlanPath::try_new(par_file.to_string_lossy().into_owned()) {
                        let mut opts_par_err = base_plan_options(par_pp);
                        opts_par_err.worker_mode = CliExecutionMode::WorkspaceWrite;
                        opts_par_err.capacity = PlanCapacity::Explicit(Capacity::const_new::<2>());
                        prop_assert!(run_ports(&opts_par_err, FakeProcessRunner::new(), false).is_err());
                    }

                    // build_plan_router_with_gates error inside prepare_plan_execution (line 712)
                    let miss_wt_yaml = "tasks:\n- id: T-1\n  title: One\n  status: pending\n  git_worktree_path: absent_dir\n";
                    let miss_wt_file = tmp.0.join("miss_wt.yaml");
                    prop_assert!(fs::write(&miss_wt_file, miss_wt_yaml).is_ok());
                    if let Ok(m_pp) = PlanPath::try_new(miss_wt_file.to_string_lossy().into_owned()) {
                        let opts_m = base_plan_options(m_pp);
                        prop_assert!(run_ports(&opts_m, FakeProcessRunner::new(), false).is_err());
                    }

                    // 2. Execute fresh durable with WorkspaceWrite + git worktree via execute_plan_with_ports
                    //    AND execute_plan_with_spawner_clock_and_temp_id (with Starter catalog + failure diagnostic!)
                    let state_ok = tmp.0.join("state_ok");
                    if let Ok(sd_ok) = StateDirPath::try_new(state_ok.to_string_lossy().into_owned()) {
                        let mut opts_exec = opts_base.clone();
                        opts_exec.worker_mode = CliExecutionMode::WorkspaceWrite;
                        opts_exec.state_dir = Some(sd_ok.clone());
                        let mut runner = FakeProcessRunner::new();
                        runner.push_stdout("{\"outcome\":1,\"context_delta\":[\"done\"]}");
                        let res = run_ports(&opts_exec, runner, false);
                        prop_assert!(res.is_ok());

                        // load_validated_resume_state_readonly on valid dir
                        prop_assert!(super::super::load_validated_resume_state_readonly(&sd_ok).is_ok());

                        // validate_fresh_dir_empty when state_ok already has non-empty event log -> err (line 161-164)
                        prop_assert!(super::super::validate_fresh_state_readonly(&sd_ok).is_err());

                        // Corrupt provenance.jsonl on state_ok -> execute_resumed_persistent fails closed
                        let mut opts_res = opts_exec.clone();
                        opts_res.resume = ResumeMode::Resume;
                        let bad_prov = "{bad\n";
                        prop_assert!(fs::write(state_ok.join("provenance.jsonl"), bad_prov).is_ok());
                        prop_assert!(run_ports(&opts_res, FakeProcessRunner::new(), false).is_err());
                        drop(fs::remove_file(state_ok.join("provenance.jsonl")));

                        // Mismatched capacity on validate_resume_state_readonly -> verify_resumed_plan Err (plan_runner.rs:304)
                        prop_assert!(super::super::validate_resume_state_readonly(
                            &sd_ok,
                            &compiled,
                            steps.as_slice(),
                            &persisted,
                            PlanCapacity::Explicit(Capacity::const_new::<2>()), None,
                        ).is_err());

                        // Fresh run on already-populated state_ok -> execute_fresh_persistent Err (plan_runner.rs:467)
                        prop_assert!(run_ports(&opts_exec, FakeProcessRunner::new(), false).is_err());

                        // Held writer lock on state_ok -> execute_resumed_persistent hits open_session_logs_with_guard Err (plan_runner.rs:561)
                        if let Ok(held_p) = SessionPersistence::open(&state_ok)
                            && let Ok(_held_logs) = held_p.open_session_logs::<String>()
                        {
                            prop_assert!(run_ports(&opts_res, FakeProcessRunner::new(), false).is_err());
                        }

                        // Read-only provenance.jsonl on state_ok -> passes readonly preflight, fails DurableProvenanceIndex::load (plan_runner.rs:566)
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt as _;
                            let prov_ro = state_ok.join("provenance.jsonl");
                            prop_assert!(fs::write(&prov_ro, "").is_ok());
                            drop(fs::set_permissions(&prov_ro, fs::Permissions::from_mode(0o400)));
                            let ro_res = run_ports(&opts_res, FakeProcessRunner::new(), false);
                            drop(fs::set_permissions(&prov_ro, fs::Permissions::from_mode(0o600)));
                            drop(fs::remove_file(&prov_ro));
                            prop_assert!(ro_res.is_err());
                        }

                        // Corrupt event_log.jsonl -> validate_fresh_state_readonly (plan_runner.rs:160) & open_fresh_persistent_logs_and_bindings_dyn (plan_runner.rs:326)
                        let bad_fresh = tmp.0.join("bad_fresh_log");
                        prop_assert!(fs::create_dir_all(&bad_fresh).is_ok());
                        prop_assert!(fs::write(bad_fresh.join("event_log.jsonl"), "not-json\n").is_ok());
                        if let Ok(sd_bf) = StateDirPath::try_new(bad_fresh.to_string_lossy().into_owned()) {
                            prop_assert!(super::super::validate_fresh_state_readonly(&sd_bf).is_err());
                            if let Ok(enc_bf) = SerializedPlanBindings::try_encode(&persisted)
                                && let Ok(ic_bf) = Context::try_new(vec!["init".to_owned()])
                            {
                                prop_assert!(super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                                    &sd_bf,
                                    &enc_bf,
                                    &ic_bf,
                                    |_| Ok(()),
                                    |_| Ok(()),
                                ).is_err());
                            }
                        }

                        // Gate config in prepare_plan_execution -> covers CompileMode::GateLoop (plan_runner.rs:712) & gate_policy.map (plan_runner.rs:736)
                        if let Ok(gcmd) = GateCommandLine::try_new("true".to_owned()) {
                            let mut opts_gated = opts_base.clone();
                            opts_gated.max_ticks = MaxTicks::const_new::<32>();
                            opts_gated.gate_config = Some(GateCliConfig {
                                source: GateSpecSource::Commands(vec![gcmd]),
                                max_tries: MaxTaskTries::const_new::<2>(),
                            });
                            let mut g_runner = FakeProcessRunner::new();
                            g_runner.push_stdout("{\"outcome\":1,\"context_delta\":[\"gated\"]}");
                            g_runner.push_stdout("");
                            let g_res = run_ports(&opts_gated, g_runner, false);
                            prop_assert!(g_res.is_ok());
                        }

                        // Exact 3rd tick single-task spawn failure -> finish_budget_stop_dyn Halted(Idle)!
                        let mut opts_halt3 = opts_base.clone();
                        opts_halt3.max_ticks = MaxTicks::const_new::<3>();
                        let mut h3_runner = FakeProcessRunner::new();
                        h3_runner.push_error(ProcessError::NoScriptedResponse);
                        let h3_res = run_ports(&opts_halt3, h3_runner, false);
                        let is_h3_idle = matches!(h3_res, Err(AppError::SessionHalted(HaltKind::Idle)));
                        prop_assert!(is_h3_idle);

                        // Durable run with max_ticks = 1 -> has_drain_work == false at tick budget (execution.rs:1117)!
                        let state_t1 = tmp.0.join("state_t1");
                        if let Ok(sd_t1) = StateDirPath::try_new(state_t1.to_string_lossy().into_owned()) {
                            let mut opts_t1 = opts_base.clone();
                            opts_t1.state_dir = Some(sd_t1);
                            opts_t1.max_ticks = MaxTicks::const_new::<1>();
                            let t1_res = run_ports(&opts_t1, FakeProcessRunner::new(), false);
                            let is_t1_resumable = matches!(
                                t1_res,
                                Err(AppError::TickBudgetExceeded {
                                    resumability: crate::session::BudgetStopResumability::Resumable,
                                    ..
                                })
                            );
                            prop_assert!(is_t1_resumable);
                        }

                        // Transient run with NeverExitSpawner & max_blocked_polls = 2 -> hits BudgetTrigger::BlockedPoll (execution.rs:345)!
                        let mut opts_bp = opts_base.clone();
                        opts_bp.max_blocked_polls = MaxBlockedPolls::const_new::<2>();
                        let bp_res = crate::execute_plan_with_ports(
                            &opts_bp,
                            NeverExitSpawner,
                            &ManualClock::new(),
                            &OsTempIdPort::new(),
                            &PropDrainWait,
                            &AtomicBool::new(false),
                            |_| {},
                        );
                        let is_bp_err = matches!(
                            bp_res,
                            Err(AppError::BlockedPollBudgetExceeded {
                                resumability: crate::session::BudgetStopResumability::Transient,
                                ..
                            })
                        );
                        prop_assert!(is_bp_err);

                        // A signal preserves the operator's steering even during cancellation.
                        for pre_cancel in [false, true] {
                            let state_ic = tmp.0.join(if pre_cancel { "state_ic_yes" } else { "state_ic_no" });
                            if let Ok(sd_ic) = StateDirPath::try_new(state_ic.to_string_lossy().into_owned()) {
                                let mut opts_ic1 = opts_base.clone();
                                opts_ic1.state_dir = Some(sd_ic.clone());
                                opts_ic1.max_ticks = MaxTicks::const_new::<1>();
                                prop_assert!(run_ports(&opts_ic1, FakeProcessRunner::new(), false).is_err());
                                if let Ok(p_ic) = SessionPersistence::open(&state_ic)
                                    && let Ok((st_ic, clog_ic, ctxs_ic)) = p_ic.open_session_logs::<String>()
                                    && let Ok(mut c_ic) = Coordinator::recover_with_context_sink(
                                        st_ic,
                                        symbiote_atlas::InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                                        IdlePropWorker,
                                        DeterministicEnv::new(),
                                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                                        ctxs_ic,
                                        clog_ic,
                                    )
                                {
                                    prop_assert!(c_ic.tick().is_ok()); // JobSubmitted
                                    if pre_cancel {
                                        prop_assert!(c_ic.request_cancel(JobId::const_new::<1>()).is_ok());
                                        prop_assert!(c_ic.pause_admissions().is_ok());
                                    }
                                }
                                let mut opts_ic2 = opts_base.clone();
                                opts_ic2.state_dir = Some(sd_ic);
                                opts_ic2.resume = ResumeMode::Resume;
                                let mut steering = None;
                                let ic_res = crate::execute_plan_with_ports(
                                    &opts_ic2,
                                    NeverExitSpawner,
                                    &ManualClock::new(),
                                    &OsTempIdPort::new(),
                                    &PropDrainWait,
                                    &AtomicBool::new(true),
                                    |line| {
                                        let event: serde_json::Value = serde_json::from_str(line).expect("progress");
                                        if event["event"] == "steering_applied" {
                                            steering = Some(event["steering_state"].clone());
                                        }
                                    },
                                );
                                // The previous writer left no evidence that the program stopped.
                                prop_assert_eq!(ic_res, Err(AppError::Interrupted {
                                    resumability: crate::InterruptResumability::ReconcileRequired,
                                }));
                                let expected = if pre_cancel { "paused" } else { "running" };
                                prop_assert_eq!(steering, Some(serde_json::json!(expected)));
                            }
                        }

                        // Parallel 2-task durable plan with synthetic PlanFork marked InDoubt ->
                        // resuming via execute_plan_with_ports exercises drive_plan_coordinator synthetic recovery (execution.rs:1131-1134)!
                        let fork_yaml = "tasks:\n- id: T-F1\n  title: Fork one\n  status: pending\n- id: T-F2\n  title: Fork two\n  status: pending\n";
                        let fork_plan = tmp.0.join("fork_resume.yaml");
                        let state_fork = tmp.0.join("state_fork");
                        prop_assert!(fs::write(&fork_plan, fork_yaml).is_ok());
                        if let (Ok(fpp), Ok(sd_fk)) = (
                            PlanPath::try_new(fork_plan.to_string_lossy().into_owned()),
                            StateDirPath::try_new(state_fork.to_string_lossy().into_owned()),
                        ) {
                            let mut opts_fk1 = base_plan_options(fpp);
                            opts_fk1.state_dir = Some(sd_fk);
                            opts_fk1.max_ticks = MaxTicks::const_new::<1>();
                            prop_assert!(run_ports(&opts_fk1, FakeProcessRunner::new(), false).is_err());
                            if let Ok(p_fk) = SessionPersistence::open(&state_fork)
                                && let Ok((st_fk, clog_fk, ctxs_fk)) = p_fk.open_session_logs::<String>()
                                && let Ok(mut c_fk) = Coordinator::recover_with_context_sink(
                                    st_fk,
                                    symbiote_atlas::InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                                    IdlePropWorker,
                                    DeterministicEnv::new(),
                                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                                    ctxs_fk,
                                    clog_fk,
                                )
                            {
                                prop_assert!(c_fk.tick().is_ok()); // JobSubmitted (synthetic PlanFork)
                                prop_assert!(c_fk.mark_in_doubt(JobId::const_new::<1>()).is_ok());
                            }
                            let mut opts_fk2 = opts_fk1;
                            opts_fk2.resume = ResumeMode::Resume;
                            opts_fk2.max_ticks = MaxTicks::const_new::<32>();
                            let mut fk_runner = FakeProcessRunner::new();
                            fk_runner.push_stdout("{\"outcome\":1,\"context_delta\":[\"f1\"]}");
                            fk_runner.push_stdout("{\"outcome\":1,\"context_delta\":[\"f2\"]}");
                            let fk_res = run_ports(&opts_fk2, fk_runner, false);
                            prop_assert!(fk_res.is_ok());
                        }

                        // load_readonly_context_log NonRegular (directory) & DanglingSymlink on contexts.jsonl
                        let ctx_p = state_ok.join("contexts.jsonl");
                        let orig_ctx = fs::read(&ctx_p).ok();
                        drop(fs::remove_file(&ctx_p));
                        prop_assert!(fs::create_dir(&ctx_p).is_ok());
                        prop_assert!(super::super::load_validated_resume_state_readonly(&sd_ok).is_ok());
                        drop(fs::remove_dir(&ctx_p));
                        #[cfg(unix)]
                        {
                            drop(std::os::unix::fs::symlink(state_ok.join("missing_ctx"), &ctx_p));
                            prop_assert!(super::super::load_validated_resume_state_readonly(&sd_ok).is_ok());
                            drop(fs::remove_file(&ctx_p));
                        }
                        if let Some(orig) = orig_ctx {
                            prop_assert!(fs::write(&ctx_p, orig).is_ok());
                        }
                    }

                    // Starter catalog + failing process -> covers catalog_for_mode(Starter), catalog_ids_for_mode(Starter),
                    // failure_diagnostic (execution.rs:668, 796), and execute_plan_with_spawner_clock_and_temp_id!
                    let mut opts_fail = opts_base.clone();
                    opts_fail.catalog = CatalogMode::Starter;
                    let mut fail_runner = FakeProcessRunner::new();
                    fail_runner.push_output(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::const_new::<2>()),
                        String::new(),
                        "boom".to_owned(),
                    ));
                    let clock = ManualClock::new();
                    let fail_res = crate::execute_plan_with_spawner_clock_and_temp_id(
                        &opts_fail,
                        crate::SyncRunnerSpawner(&mut fail_runner),
                        &clock,
                        OsTempIdPort::new(),
                        |duration| { let _ = clock.advance(duration); },
                        |_| {},
                    );
                    prop_assert!(fail_res.is_err());
                    prop_assert_eq!(fail_runner.recorded().len(), 2);

                    // Pre-set interrupt flag on Transient AND Durable runs -> covers handle_interrupt_dyn + finish_interrupt_emission!
                    let mut opts_int_tr = opts_base.clone();
                    opts_int_tr.state_dir = None;
                    let int_tr_res = run_ports(&opts_int_tr, FakeProcessRunner::new(), true);
                    let is_tr_int = matches!(
                        int_tr_res,
                        Err(AppError::Interrupted { resumability: crate::InterruptResumability::Clean(crate::session::BudgetStopResumability::Transient) })
                    );
                    prop_assert!(is_tr_int);

                    let state_int = tmp.0.join("state_int");
                    if let Ok(sd_int) = StateDirPath::try_new(state_int.to_string_lossy().into_owned()) {
                        let mut opts_int_dur = opts_base.clone();
                        opts_int_dur.state_dir = Some(sd_int);
                        let int_dur_res = run_ports(&opts_int_dur, FakeProcessRunner::new(), true);
                        let is_dur_int = matches!(
                            int_dur_res,
                            Err(AppError::Interrupted { resumability: crate::InterruptResumability::Clean(crate::session::BudgetStopResumability::Resumable) })
                        );
                        prop_assert!(is_dur_int);

                        // Interrupt the resumed run again before its first submission.
                        let mut opts_int_res = opts_int_dur;
                        opts_int_res.resume = ResumeMode::Resume;
                        let int_res2 = run_ports(&opts_int_res, FakeProcessRunner::new(), true);
                        prop_assert_eq!(int_res2, Err(AppError::Interrupted {
                            resumability: crate::InterruptResumability::Clean(crate::session::BudgetStopResumability::Resumable)
                        }));
                    }

                    // 3. validate_fresh_dir_empty, validate_fresh_state_readonly, validate_resume_state_readonly,
                    //    and open_fresh_persistent_logs_and_bindings_with_* hooks!
                    let not_a_dir = tmp.0.join("regular_file");
                    prop_assert!(fs::write(&not_a_dir, "x").is_ok());
                    if let Ok(sd_file) = StateDirPath::try_new(not_a_dir.to_string_lossy().into_owned()) {
                        prop_assert!(super::super::validate_fresh_state_readonly(&sd_file).is_err());
                        prop_assert!(super::super::validate_resume_state_readonly(
                            &sd_file, &compiled, steps.as_slice(), &persisted, PlanCapacity::Default, None
                        ).is_err());
                    }
                    // Parent traversal through missing dir in validate_fresh_state_readonly (line 183)
                    let bad_trav = tmp.0.join("no_such_dir/../x");
                    if let Ok(sd_trav) = StateDirPath::try_new(bad_trav.to_string_lossy().into_owned()) {
                        prop_assert!(super::super::validate_fresh_state_readonly(&sd_trav).is_err());
                    }
                    // Non-empty dir without event_log.jsonl & with empty event_log.jsonl
                    let nonempty_dir = tmp.0.join("nonempty");
                    prop_assert!(fs::create_dir_all(&nonempty_dir).is_ok());
                    if let Ok(sd_ne) = StateDirPath::try_new(nonempty_dir.to_string_lossy().into_owned()) {
                        // Empty dir (no event_log.jsonl) -> empty state dir refusal
                        let empty_res = super::super::validate_resume_state_readonly(
                            &sd_ne, &compiled, steps.as_slice(), &persisted, PlanCapacity::Default, None
                        );
                        let is_empty_resume = matches!(
                            empty_res,
                            Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                                if detail.contains("cannot resume empty state directory")
                                    && detail.contains("zero persisted events")
                        );
                        prop_assert!(is_empty_resume);
                        let rec_empty = super::super::require_non_empty_event_snapshot(
                            super::super::SessionMutationAction::Reconcile,
                            &sd_ne,
                            &EventLogSnapshot::new(),
                        );
                        let is_empty_reconcile = matches!(
                            rec_empty,
                            Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                                if detail.contains("cannot reconcile empty state directory")
                                    && detail.contains("zero persisted events")
                        );
                        prop_assert!(is_empty_reconcile);
                        // Only empty contexts.jsonl -> empty state dir refusal
                        prop_assert!(fs::write(nonempty_dir.join("contexts.jsonl"), "").is_ok());
                        let empty_ctx_res = super::super::validate_resume_state_readonly(
                            &sd_ne, &compiled, steps.as_slice(), &persisted, PlanCapacity::Default, None
                        );
                        let is_empty_ctx_resume = matches!(
                            empty_ctx_res,
                            Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                                if detail.contains("cannot resume empty state directory")
                                    && detail.contains("zero persisted events")
                        );
                        prop_assert!(is_empty_ctx_resume);
                        // Non-empty contexts.jsonl without event_log.jsonl -> damage refusal
                        prop_assert!(fs::write(nonempty_dir.join("contexts.jsonl"), "x").is_ok());
                        let nonempty_ctx_res = super::super::validate_resume_state_readonly(
                            &sd_ne, &compiled, steps.as_slice(), &persisted, PlanCapacity::Default, None
                        );
                        let is_nonempty_ctx_damage = matches!(
                            nonempty_ctx_res,
                            Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
                        );
                        prop_assert!(is_nonempty_ctx_damage);
                        drop(fs::remove_file(nonempty_dir.join("contexts.jsonl")));
                        // Stray entry without event_log.jsonl -> damage refusal
                        prop_assert!(fs::write(nonempty_dir.join("stray.txt"), "hi").is_ok());
                        prop_assert!(super::super::validate_fresh_state_readonly(&sd_ne).is_err());
                        let stray_res = super::super::validate_resume_state_readonly(
                            &sd_ne, &compiled, steps.as_slice(), &persisted, PlanCapacity::Default, None
                        );
                        let is_stray_damage = matches!(
                            stray_res,
                            Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
                        );
                        prop_assert!(is_stray_damage);
                        // Empty event_log.jsonl
                        prop_assert!(fs::write(nonempty_dir.join("event_log.jsonl"), "").is_ok());
                        prop_assert!(super::super::validate_fresh_state_readonly(&sd_ne).is_err());
                        prop_assert!(super::super::validate_resume_state_readonly(
                            &sd_ne, &compiled, steps.as_slice(), &persisted, PlanCapacity::Default, None
                        ).is_err());
                    }
                    // Unreadable dir -> read_dir error in validate_fresh_dir_empty (lines 149-151)
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        let unread = tmp.0.join("unread_dir");
                        prop_assert!(fs::create_dir_all(&unread).is_ok());
                        if let Ok(sd_un) = StateDirPath::try_new(unread.to_string_lossy().into_owned()) {
                            drop(fs::set_permissions(&unread, fs::Permissions::from_mode(0o000)));
                            let r = super::super::validate_fresh_state_readonly(&sd_un);
                            drop(fs::set_permissions(&unread, fs::Permissions::from_mode(0o700)));
                            prop_assert!(r.is_err());
                        }
                    }

                    // validate_fresh_state_under_guard error paths + open_fresh_persistent_logs_and_bindings_with_* hooks
                    if let Ok(enc) = encoded {
                        let hook_dir = tmp.0.join("hook_state");
                        if let Ok(sd_h) = StateDirPath::try_new(hook_dir.to_string_lossy().into_owned())
                            && let Ok(init_c) = Context::try_new(vec!["init".to_owned()])
                        {
                            // after_guard returns Err (line 326)
                            let ag_res = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                                &sd_h,
                                &enc,
                                &init_c,
                                |_| Err(AppError::MissingConfig("after_guard")),
                                |_| Ok(()),
                            );
                            prop_assert!(ag_res.is_err());
                            // before_commit returns Err (line 341)
                            let bc_res = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                                &sd_h,
                                &enc,
                                &init_c,
                                |_| Ok(()),
                                |_| Err(AppError::MissingConfig("before_commit")),
                            );
                            prop_assert!(bc_res.is_err());
                            // sync_bindings_dir returns Err -> rollback path
                            let sync_res = super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                                &sd_h,
                                &enc,
                                &init_c,
                                || {},
                                |_| Ok(()),
                                |_| Ok(()),
                                |_, _| Err(AppError::Io { operation: "sync", detail: "boom".to_owned() }),
                            );
                            prop_assert!(sync_res.is_err());
                            // before_open races by populating dir -> validate_fresh_state_under_guard fails (line 206)!
                            let race_dir = tmp.0.join("race_state");
                            if let Ok(sd_r) = StateDirPath::try_new(race_dir.to_string_lossy().into_owned()) {
                                let rd_clone = race_dir.clone();
                                let race_res = super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                                    &sd_r,
                                    &enc,
                                    &init_c,
                                    move || {
                                        drop(fs::create_dir_all(&rd_clone));
                                        drop(fs::write(rd_clone.join("raced.txt"), "x"));
                                    },
                                    |_| Ok(()),
                                    |_| Ok(()),
                                );
                                prop_assert!(race_res.is_err());
                            }
                            // validate_fresh_state_under_guard: non-empty snapshot & full context store (lines 197-207)
                            if let Ok(e1) = EventId::try_new(1, 1) {
                                let mut full_cs = ContextStore::with_start_id(
                                    ContextId::const_new::<9_223_372_036_854_775_807>(),
                                );
                                let _ = full_cs.intern(Context::empty());
                                let empty_d = tmp.0.join("empty_guard");
                                prop_assert!(fs::create_dir_all(&empty_d).is_ok());
                                let full_res = super::super::validate_fresh_state_under_guard(
                                    &sd_h,
                                    &empty_d,
                                    &EventLogSnapshot::default(),
                                    &full_cs,
                                    &init_c,
                                );
                                prop_assert!(full_res.is_err());
                                let mut snap_ne = EventLogSnapshot::default();
                                snap_ne.rejected.push(e1);
                                let ne_res = super::super::validate_fresh_state_under_guard(
                                    &sd_h,
                                    &empty_d,
                                    &snap_ne,
                                    &ContextStore::new(),
                                    &init_c,
                                );
                                prop_assert!(ne_res.is_err());
                            }
                            // Unstarted leftover startup, torn first line, bindings replacement,
                            // temp cleanup, and non-empty artifacts / invalid leftover refusals.
                            let left_dir = tmp.0.join("prop_leftovers");
                            prop_assert!(fs::create_dir_all(left_dir.join("artifacts")).is_ok());
                            let wrote_torn = fs::write(left_dir.join("event_log.jsonl"), b"{\"kind\":\"torn").is_ok();
                            prop_assert!(wrote_torn);
                            prop_assert!(fs::write(left_dir.join("contexts.jsonl"), b"").is_ok());
                            prop_assert!(fs::write(left_dir.join("plan_bindings.json"), enc.as_bytes()).is_ok());
                            let wrote_btmp = fs::write(left_dir.join(".plan_bindings.json.tmp.2.1"), b"{\"format_version\":2").is_ok();
                            prop_assert!(wrote_btmp);
                            prop_assert!(fs::write(left_dir.join(".event_log.jsonl.tmp.2.0"), b"").is_ok());
                            prop_assert!(fs::write(left_dir.join(".contexts.jsonl.tmp.2.0"), b"").is_ok());
                            if let Ok(sd_l) = StateDirPath::try_new(left_dir.to_string_lossy().into_owned()) {
                                let open_left = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                                    &sd_l,
                                    &enc,
                                    &init_c,
                                    |_| Ok(()),
                                    |_| Ok(()),
                                );
                                prop_assert!(open_left.is_ok());
                                drop(open_left);
                                prop_assert!(!left_dir.join(".plan_bindings.json.tmp.2.1").exists());
                                prop_assert!(!left_dir.join(".event_log.jsonl.tmp.2.0").exists());
                            }
                            // Empty event_log.jsonl + valid bindings replaced in before_commit -> fails closed.
                            let rr_dir = tmp.0.join("prop_replace_race");
                            prop_assert!(fs::create_dir_all(&rr_dir).is_ok());
                            prop_assert!(fs::write(rr_dir.join("event_log.jsonl"), b"").is_ok());
                            prop_assert!(fs::write(rr_dir.join("plan_bindings.json"), enc.as_bytes()).is_ok());
                            if let Ok(sd_rr) = StateDirPath::try_new(rr_dir.to_string_lossy().into_owned()) {
                                let rr = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                                    &sd_rr,
                                    &enc,
                                    &init_c,
                                    |_| Ok(()),
                                    |cdir| {
                                        let p = cdir.join("plan_bindings.json");
                                        let staged = cdir.join(".plan_bindings.race-swap");
                                        fs::write(&staged, b"{}")
                                            .and_then(|()| fs::rename(&staged, &p))
                                            .map_err(|e| AppError::Io { operation: "swap", detail: e.to_string() })
                                    },
                                );
                                prop_assert!(rr.is_err());
                            }
                            // Temp cleanup branches: swapped temp, pre-removed temp, sync error after removal.
                            let tr_dir = tmp.0.join("prop_temp_swap");
                            prop_assert!(fs::create_dir_all(&tr_dir).is_ok());
                            prop_assert!(fs::write(tr_dir.join("event_log.jsonl"), b"").is_ok());
                            prop_assert!(fs::write(tr_dir.join(".plan_bindings.json.tmp.5.5"), b"").is_ok());
                            if let Ok(sd_tr) = StateDirPath::try_new(tr_dir.to_string_lossy().into_owned()) {
                                let swapped = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                                    &sd_tr,
                                    &enc,
                                    &init_c,
                                    |_| Ok(()),
                                    |cdir| {
                                        let p = cdir.join(".plan_bindings.json.tmp.5.5");
                                        let staged = cdir.join(".temp.race-swap");
                                        fs::write(&staged, b"swapped")
                                            .and_then(|()| fs::rename(&staged, &p))
                                            .map_err(|e| AppError::Io { operation: "swap", detail: e.to_string() })
                                    },
                                );
                                prop_assert!(swapped.is_err());
                            }
                            let tv_dir = tmp.0.join("prop_temp_vanish");
                            prop_assert!(fs::create_dir_all(&tv_dir).is_ok());
                            prop_assert!(fs::write(tv_dir.join("event_log.jsonl"), b"").is_ok());
                            prop_assert!(fs::write(tv_dir.join(".plan_bindings.json.tmp.6.6"), b"").is_ok());
                            if let Ok(sd_tv) = StateDirPath::try_new(tv_dir.to_string_lossy().into_owned()) {
                                let vanished = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                                    &sd_tv,
                                    &enc,
                                    &init_c,
                                    |_| Ok(()),
                                    |cdir| {
                                        fs::remove_file(cdir.join(".plan_bindings.json.tmp.6.6"))
                                            .map_err(|e| AppError::Io { operation: "rm", detail: e.to_string() })
                                    },
                                );
                                prop_assert!(vanished.is_ok());
                                drop(vanished);
                            }
                            let ts_dir = tmp.0.join("prop_temp_sync_err");
                            prop_assert!(fs::create_dir_all(&ts_dir).is_ok());
                            prop_assert!(fs::write(ts_dir.join("event_log.jsonl"), b"").is_ok());
                            prop_assert!(fs::write(ts_dir.join(".plan_bindings.json.tmp.7.7"), b"").is_ok());
                            if let Ok(sd_ts) = StateDirPath::try_new(ts_dir.to_string_lossy().into_owned()) {
                                let sync_err = super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                                    &sd_ts,
                                    &enc,
                                    &init_c,
                                    || {},
                                    |_| Ok(()),
                                    |_| Ok(()),
                                    |_, _| Err(AppError::Io { operation: "sync", detail: "boom".to_owned() }),
                                );
                                prop_assert!(sync_err.is_err());
                            }
                            // Refusal branches: non-empty artifacts, corrupt bindings, corrupt contexts,
                            // bad log temp, bad bindings temp, oversized bindings temp.
                            let bad_dir = tmp.0.join("prop_bad_leftovers");
                            prop_assert!(fs::create_dir_all(bad_dir.join("artifacts")).is_ok());
                            prop_assert!(fs::write(bad_dir.join("event_log.jsonl"), b"").is_ok());
                            prop_assert!(fs::write(bad_dir.join("artifacts/keep.txt"), b"x").is_ok());
                            if let Ok(sd_bad) = StateDirPath::try_new(bad_dir.to_string_lossy().into_owned()) {
                                prop_assert!(super::super::validate_fresh_state_readonly(&sd_bad).is_err());
                                drop(fs::remove_file(bad_dir.join("artifacts/keep.txt")));
                                prop_assert!(fs::write(bad_dir.join("plan_bindings.json"), b"bad").is_ok());
                                prop_assert!(super::super::validate_fresh_state_readonly(&sd_bad).is_err());
                                drop(fs::remove_file(bad_dir.join("plan_bindings.json")));
                                prop_assert!(fs::write(bad_dir.join(".event_log.jsonl.tmp.3.1"), b"x").is_ok());
                                prop_assert!(super::super::validate_fresh_state_readonly(&sd_bad).is_err());
                                drop(fs::remove_file(bad_dir.join(".event_log.jsonl.tmp.3.1")));
                                prop_assert!(fs::write(bad_dir.join(".plan_bindings.json.tmp.3.1"), b"nope").is_ok());
                                prop_assert!(super::super::validate_fresh_state_readonly(&sd_bad).is_err());
                                if let Ok(f) = fs::OpenOptions::new()
                                    .write(true)
                                    .truncate(true)
                                    .open(bad_dir.join(".plan_bindings.json.tmp.3.1"))
                                {
                                    drop(f.set_len(
                                        (super::super::MAX_PLAN_BINDINGS_BYTES + 1) as u64,
                                    ));
                                }
                                prop_assert!(super::super::validate_fresh_state_readonly(&sd_bad).is_err());
                                drop(fs::remove_file(bad_dir.join(".plan_bindings.json.tmp.3.1")));
                                prop_assert!(fs::write(bad_dir.join("contexts.jsonl"), b"bad\n").is_ok());
                                prop_assert!(super::super::validate_fresh_state_readonly(&sd_bad).is_err());
                            }
                            // Empty event_log.jsonl + valid non-empty contexts.jsonl -> startable via readonly check.
                            let ctx_ok_dir = tmp.0.join("prop_ctx_ok");
                            prop_assert!(fs::create_dir_all(&ctx_ok_dir).is_ok());
                            prop_assert!(fs::write(ctx_ok_dir.join("event_log.jsonl"), b"").is_ok());
                            let wrote_ctx_ok = fs::write(
                                ctx_ok_dir.join("contexts.jsonl"),
                                b"{\"format_version\":2,\"kind\":\"entry\",\"id\":1,\"context\":[\"init\"]}\n",
                            ).is_ok();
                            prop_assert!(wrote_ctx_ok);
                            if let Ok(sd_co) = StateDirPath::try_new(ctx_ok_dir.to_string_lossy().into_owned()) {
                                prop_assert!(super::super::validate_fresh_state_readonly(&sd_co).is_ok());
                            }
                        }
                    }
                }
            }
        }

        #[test]
        fn execution_helpers_cover_provenance_terminal_synthetic_telemetry_and_tick_outcomes(
            oid_hex in "[0-9a-f]{40}",
        ) {
            // catalog_for_mode & catalog_ids_for_mode
            let none_catalog = catalog_for_mode(CatalogMode::None);
            let starter_catalog = catalog_for_mode(CatalogMode::Starter);
            let none_ids = catalog_ids_for_mode(CatalogMode::None);
            let starter_ids = catalog_ids_for_mode(CatalogMode::Starter);
            prop_assert!(none_ids.is_empty());
            prop_assert!(!starter_ids.is_empty());
            for id in &starter_ids {
                let v1 = symbiote_atlas::PatternVersion::const_new::<1>();
                prop_assert!(symbiote_atlas::PatternCatalog::get(&none_catalog, id, v1).is_none());
                prop_assert!(symbiote_atlas::PatternCatalog::get(&starter_catalog, id, v1).is_some());
            }

            // TelemetryEmissionTracker all branches
            let mut tracker = TelemetryEmissionTracker::default();
            let mut emitted = Vec::new();
            let j1 = JobId::const_new::<1>();
            // Zero elapsed & zero bytes -> suppressed
            tracker.emit_active(
                &[WorkerProgressTelemetry { job_id: j1, elapsed_ms: 0, bytes_observed: 0, idle_ms: 0 }],
                &mut |line| emitted.push(line.to_owned()),
            );
            prop_assert!(emitted.is_empty());
            // Zero elapsed, non-zero bytes -> emitted; duplicate -> suppressed
            let snap_b = WorkerProgressTelemetry { job_id: j1, elapsed_ms: 0, bytes_observed: 12, idle_ms: 0 };
            tracker.emit_active(&[snap_b], &mut |line| emitted.push(line.to_owned()));
            tracker.emit_active(&[snap_b], &mut |line| emitted.push(line.to_owned()));
            prop_assert_eq!(emitted.len(), 1);
            // Completed with same (0, 12) -> suppressed; with different (0, 24) after prior -> emitted!
            tracker.emit_completed(j1, Some(snap_b), &mut |line| emitted.push(line.to_owned()));
            prop_assert_eq!(emitted.len(), 1);
            tracker.emit_active(&[snap_b], &mut |line| emitted.push(line.to_owned()));
            let snap_b2 = WorkerProgressTelemetry { job_id: j1, elapsed_ms: 0, bytes_observed: 24, idle_ms: 0 };
            tracker.emit_completed(j1, Some(snap_b2), &mut |line| emitted.push(line.to_owned()));
            prop_assert_eq!(emitted.len(), 3);
            // Completed with None -> no-op
            tracker.emit_completed(j1, None, &mut |line| emitted.push(line.to_owned()));
            prop_assert_eq!(emitted.len(), 3);
            // Positive elapsed_ms with zero bytes -> covers elapsed_ms > 0 true branch in emit_active & emit_completed!
            let j2 = JobId::const_new::<2>();
            let snap_t = WorkerProgressTelemetry { job_id: j2, elapsed_ms: 250, bytes_observed: 0, idle_ms: 0 };
            tracker.emit_active(&[snap_t], &mut |line| emitted.push(line.to_owned()));
            prop_assert_eq!(emitted.len(), 4);
            let snap_t2 = WorkerProgressTelemetry { job_id: j2, elapsed_ms: 500, bytes_observed: 0, idle_ms: 0 };
            tracker.emit_completed(j2, Some(snap_t2), &mut |line| emitted.push(line.to_owned()));
            prop_assert_eq!(emitted.len(), 5);

            // Signal-emitter path inside emit_active driven deterministically with no real clock
            let telem_root = PropPlanDir::new()?;
            let telem_dir = telem_root.0.join("telemetry_state");
            fs::create_dir_all(&telem_dir)?;
            let mut emitter_tracker = TelemetryEmissionTracker::for_state_dir(Some(&telem_dir));
            let mut emitter_lines = Vec::new();
            let snap_over1 = WorkerProgressTelemetry {
                job_id: j2,
                elapsed_ms: 60_001,
                bytes_observed: 0,
                idle_ms: 0,
            };
            let snap_over2 = WorkerProgressTelemetry {
                job_id: j2,
                elapsed_ms: 60_002,
                bytes_observed: 0,
                idle_ms: 0,
            };
            emitter_tracker
                .emit_active(&[snap_over1], &mut |line| emitter_lines.push(line.to_owned()));
            emitter_tracker
                .emit_active(&[snap_over2], &mut |line| emitter_lines.push(line.to_owned()));
            prop_assert_eq!(emitter_lines.len(), 2);
            let mut warn_buf = Vec::new();
            emitter_tracker.release_signal_emitter(&mut warn_buf);
            prop_assert!(warn_buf.is_empty());
            let raw_log = fs::read_to_string(
                telem_dir.join(symbiote_runtime::BABL_SIGNAL_LOG_FILE_NAME),
            )?;
            let sig_lines: Vec<&str> =
                raw_log.lines().filter(|line| !line.trim().is_empty()).collect();
            prop_assert_eq!(sig_lines.len(), 1);
            let val: serde_json::Value = serde_json::from_str(sig_lines[0])?;
            let summary = val["event"]["body"]["summary"].as_str().unwrap_or("");
            prop_assert!(summary.contains("latency excursion on job 2"));
            prop_assert!(summary.contains("60001"));

            if let (Ok(tmp), Ok(oid)) = (PropPlanDir::new(), GitCommitOid::try_new(oid_hex)) {
                // active_worktree_starts: incomplete span included, completed span excluded
                let prov_dir = tmp.0.join("prov");
                prop_assert!(fs::create_dir_all(&prov_dir).is_ok());
                let mut mem_art = InMemoryArtifactStore::new();
                let started_span = WorktreeCommitSpan::started(oid.clone());
                let completed_span = WorktreeCommitSpan::completed(oid.clone(), oid.clone());
                prop_assert!(record_worktree_commit_provenance(&prov_dir, &mut mem_art, JobId::const_new::<1>(), &started_span).is_ok());
                prop_assert!(record_worktree_commit_provenance(&prov_dir, &mut mem_art, JobId::const_new::<2>(), &completed_span).is_ok());
                if let Ok(loaded_idx) = DurableProvenanceIndex::load(&prov_dir) {
                    let starts = active_worktree_starts(&loaded_idx, &mem_art);
                    prop_assert_eq!(starts.len(), 1);
                    prop_assert!(starts.contains_key(&JobId::const_new::<1>()));
                    // Missing artifact blob -> load_worktree_commit_span returns Unavailable (execution.rs:188 false branch)!
                    let empty_art = InMemoryArtifactStore::new();
                    prop_assert!(active_worktree_starts(&loaded_idx, &empty_art).is_empty());
                }

                // WorktreeProvenanceTracker error paths on JobSubmitted (L133, L176) and JobSucceeded (L151)
                let single_wt_yaml = "tasks:\n- id: T-WT\n  title: Worktree task\n  status: pending\n  git_worktree_path: repo\n";
                let single_wt_file = tmp.0.join("single_wt.yaml");
                let repo_dir = tmp.0.join("repo");
                prop_assert!(fs::create_dir_all(repo_dir.join(".git")).is_ok());
                let head_line = format!("{}\n", oid.as_str());
                prop_assert!(fs::write(repo_dir.join(".git/HEAD"), &head_line).is_ok());
                prop_assert!(fs::write(&single_wt_file, single_wt_yaml).is_ok());
                if let Ok(sw_pp) = PlanPath::try_new(single_wt_file.to_string_lossy().into_owned())
                    && let Ok(sw_compiled) = load_and_compile_plan(&sw_pp, PlanFilterMode::Runnable)
                    && let Ok((_, sw_steps, _)) = super::super::build_plan_router_with_base(&sw_pp, &sw_compiled, ExecutionMode::Execute)
                    && let Ok(sw_init) = Context::try_new(vec!["wt".to_owned()])
                {
                    let mut sw_coord = Coordinator::with_context_sink(
                        InMemoryEventLogStore::new(),
                        symbiote_atlas::InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        IdlePropWorker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                        NoopContextSink,
                    );
                    prop_assert!(sw_coord.start_session(
                        SessionId::const_new::<1>(),
                        sw_compiled.workflow().clone(),
                        sw_init,
                        GuardTag::const_new::<1>(),
                    ).is_ok());
                    prop_assert!(sw_coord.tick().is_ok()); // JobCreated (JobId 1)
                    prop_assert!(sw_coord.tick().is_ok()); // JobSubmitted (JobId 1)

                    let fail_flag = Arc::new(AtomicBool::new(true));
                    let mut toggle_art = ToggleFailArtifactStore {
                        inner: InMemoryArtifactStore::new(),
                        fail_put: Arc::clone(&fail_flag),
                    };
                    let mut err_tracker = WorktreeProvenanceTracker::new(
                        &prov_dir,
                        &mut toggle_art,
                        sw_steps.as_slice(),
                        BTreeMap::new(),
                    );
                    let sub_fact = Fact::JobSubmitted {
                        job: JobId::const_new::<1>(),
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                        causes: Vec::new(),
                    };
                    let ok_fact = Fact::JobSucceeded {
                        job: JobId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        output_context_id: ContextId::const_new::<1>(),
                        proposed_expansion: None,
                        causes: Vec::new(),
                    };
                    // Fail on JobSubmitted via on_progressed_fact_opt (covers L133 & L176)
                    prop_assert!(
                        WorktreeProvenanceTracker::on_progressed_fact_opt(
                            Some(&mut err_tracker),
                            sw_coord.view(),
                            &sub_fact,
                        )
                        .is_err()
                    );
                    // Succeed on JobSubmitted (populates active_starts), then fail on JobSucceeded (covers L151)!
                    fail_flag.store(false, Ordering::Release);
                    prop_assert!(
                        WorktreeProvenanceTracker::on_progressed_fact_opt(
                            Some(&mut err_tracker),
                            sw_coord.view(),
                            &sub_fact,
                        )
                        .is_ok()
                    );
                    fail_flag.store(true, Ordering::Release);
                    prop_assert!(
                        WorktreeProvenanceTracker::on_progressed_fact_opt(
                            Some(&mut err_tracker),
                            sw_coord.view(),
                            &ok_fact,
                        )
                        .is_err()
                    );
                    // A job of an earlier run stays open when it is in doubt, so nothing is stored.
                    let job = JobId::const_new::<1>();
                    let mut reloaded = WorktreeProvenanceTracker::new(
                        &prov_dir,
                        &mut toggle_art,
                        sw_steps.as_slice(),
                        BTreeMap::from([(job, oid.clone())]),
                    );
                    let in_doubt = Fact::JobInDoubt { job, causes: Vec::new() };
                    prop_assert!(
                        reloaded.on_progressed_fact(sw_coord.view(), &in_doubt).is_ok()
                    );

                    // Mark external JobId(1) InDoubt -> covers unrecoverable_in_doubt_at_budget Some (L312-L315),
                    // classify_budget_stop Stranded via unrecoverable (L477-L478),
                    // check_normal_in_doubt_halt Err (L920-L924), AND apply_tick_outcome Blocked -> Err (L968)!
                    prop_assert!(sw_coord.mark_in_doubt(JobId::const_new::<1>()).is_ok());
                    let sw_policy = *sw_coord.policy();
                    let unrec = unrecoverable_in_doubt_at_budget(sw_coord.view(), &sw_compiled, sw_policy);
                    prop_assert!(unrec.is_some());
                    let bs_unrec = classify_budget_stop(
                        sw_coord.view(),
                        &sw_compiled,
                        sw_policy,
                        StatePersistenceMode::Transient,
                        &LoopProgress::default(),
                    );
                    let is_bs_stranded = matches!(bs_unrec, BudgetStopDisposition::Stranded(_));
                    prop_assert!(is_bs_stranded);
                    let mut halt_lines = Vec::new();
                    let halt_res = check_normal_in_doubt_halt(
                        sw_coord.view(),
                        &sw_compiled,
                        &mut |l| halt_lines.push(l.to_owned()),
                    );
                    let is_halt_err = matches!(halt_res, Err(AppError::JobsInDoubt(_)));
                    prop_assert!(is_halt_err);
                    prop_assert_eq!(halt_lines.len(), 1);

                    let opts_sw = base_plan_options(sw_pp);
                    let sw_params = PlanLoopParams {
                        options: &opts_sw,
                        compiled: &sw_compiled,
                        steps: sw_steps.as_slice(),
                        effective_capacity: Capacity::const_new::<1>(),
                        max_ticks: MaxTicks::const_new::<10>(),
                        poll_ms: PollIntervalMs::const_new::<1>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<2>(),
                    };
                    if let Ok(blk_c) = BlockedCounts::try_new(
                        AdmissionCount::const_new::<1>(),
                        CreatedJobCount::const_new::<0>(),
                    ) {
                        let mut sw_counts = LoopProgress::default();
                        let mut sw_consec = 0usize;
                        let blk_id = apply_tick_outcome(
                            TickOutcome::Blocked(blk_c),
                            sw_coord.view(),
                            &sw_params,
                            LoopMode::Normal,
                            &mut sw_counts,
                            &mut sw_consec,
                            &mut |_, _| Ok(()),
                            &mut |_| {},
                        );
                        let is_blk_id_err = matches!(blk_id, Err(AppError::JobsInDoubt(_)));
                        prop_assert!(is_blk_id_err);
                    }
                }

                // WorktreeProvenanceTracker: DrainOnly, missing job, non-root scope, fallback probe without pending_start!
                let yaml = "tasks:\n- id: T-A\n  title: A\n  status: pending\n  git_worktree_path: repo\n- id: T-B\n  title: B\n  status: pending\n  git_worktree_path: repo\n";
                let pf = tmp.0.join("fork.yaml");
                prop_assert!(fs::write(&pf, yaml).is_ok());
                if let Ok(pp) = PlanPath::try_new(pf.to_string_lossy().into_owned())
                    && let Ok(compiled) = load_and_compile_plan(&pp, PlanFilterMode::Runnable)
                    && let Ok((_, steps, _)) = super::super::build_plan_router_with_base(&pp, &compiled, ExecutionMode::Execute)
                {
                    let policy = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
                    let mut wt_art = InMemoryArtifactStore::new();
                    let mut wt_tracker = WorktreeProvenanceTracker::new(&prov_dir, &mut wt_art, steps.as_slice(), BTreeMap::new());
                    let empty_state = ExecutionState::new();
                    // DrainOnly returns early
                    wt_tracker.prepare_for_tick(empty_state.view(), policy, TickMode::DrainOnly);
                    // Unknown job in on_progressed_fact -> workdir_for_job None (line 86)
                    let sub_unknown = Fact::JobSubmitted {
                        job: JobId::const_new::<99>(),
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                        causes: Vec::new(),
                    };
                    prop_assert!(wt_tracker.on_progressed_fact(empty_state.view(), &sub_unknown).is_ok());

                    // Composite workflow: classify_terminal_view None for ready_composite_entries & ready_composite_exits,
                    // has_drain_work true for ready_composite_exits, AND WorktreeProvenanceTracker non-root scope (line 88)!
                    let p_in = PlaceId::const_new::<1>();
                    let p_out = PlaceId::const_new::<2>();
                    if let Ok(sub_wf) = symbiote_atlas::sequence(vec![CapabilityId::const_new::<1>()])
                        && let Ok(comp_tr) = Transition::try_composite(
                            TransitionId::const_new::<1>(),
                            vec![InputPort::dependency(p_in, None)],
                            vec![p_out],
                            sub_wf,
                        )
                        && let Ok(net) = PetriNet::try_new(vec![p_in, p_out], vec![comp_tr])
                        && let Ok(comp_wf) = WorkflowNet::try_new(net, p_in, p_out, Vec::new())
                        && let (Ok(e1), Ok(e2), Ok(e3), Ok(e4), Ok(e5), Ok(e6)) = (
                            EventId::try_new(1, 1),
                            EventId::try_new(1, 2),
                            EventId::try_new(1, 3),
                            EventId::try_new(1, 4),
                            EventId::try_new(1, 5),
                            EventId::try_new(1, 6),
                        )
                    {
                        let mut cst = ExecutionState::new();
                        drop(cst.apply(Proposal::new(
                            e1,
                            symbiote_kernel::Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: comp_wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        )));
                        // ready_composite_entries non-empty -> classify_terminal_view None
                        prop_assert_eq!(classify_terminal_view(cst.view()), None);
                        drop(cst.apply(Proposal::new(
                            e2,
                            symbiote_kernel::Command::EnterComposite {
                                parent_scope: ROOT_SCOPE_ID,
                                transition: TransitionId::const_new::<1>(),
                                child_scope: symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                                selected_indices: vec![0],
                                entry_context_id: ContextId::const_new::<1>(),
                            },
                        )));
                        drop(cst.apply(Proposal::new(
                            e3,
                            symbiote_kernel::Command::CreateJob {
                                scope: symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                                transition: TransitionId::const_new::<1>(),
                                job: JobId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        )));
                        // Child scope job -> workdir_for_job returns None (line 88)!
                        let sub_child = Fact::JobSubmitted {
                            job: JobId::const_new::<1>(),
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                            consumed_guidance_count: None,
                            causes: Vec::new(),
                        };
                        prop_assert!(wt_tracker.on_progressed_fact(cst.view(), &sub_child).is_ok());
                        drop(cst.apply(Proposal::new(
                            e4,
                            symbiote_kernel::Command::SubmitJob {
                                job: JobId::const_new::<1>(),
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        )));
                        drop(cst.apply(Proposal::new(
                            e5,
                            symbiote_kernel::Command::MarkRunning { job: JobId::const_new::<1>() },
                        )));
                        drop(cst.apply(Proposal::new(
                            e6,
                            symbiote_kernel::Command::ReportSuccess {
                                job: JobId::const_new::<1>(),
                                outcome: GuardTag::const_new::<1>(),
                                output_context_id: ContextId::const_new::<1>(),
                                proposed_expansion: None,
                            },
                        )));
                        // ready_composite_exits non-empty -> classify_terminal_view None & has_drain_work true!
                        prop_assert_eq!(classify_terminal_view(cst.view()), None);
                        prop_assert!(has_drain_work(cst.view(), &compiled));
                    }

                    // Stuck & Idle terminal views + classify_budget_stop Halted
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    if let Ok(g_tr) = Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::dependency(p1, Some(GuardTag::const_new::<2>()))],
                        vec![p2],
                        CapabilityId::const_new::<1001>(),
                    ) && let Ok(gnet) = PetriNet::try_new(vec![p1, p2], vec![g_tr])
                        && let Ok(gwf) = WorkflowNet::try_new(gnet, p1, p2, Vec::new())
                        && let Ok(e1) = EventId::try_new(1, 1)
                    {
                        let mut sst = ExecutionState::new();
                        drop(sst.apply(Proposal::new(
                            e1,
                            symbiote_kernel::Command::StartSession {
                                session: SessionId::const_new::<1>(),
                                workflow: gwf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: GuardTag::const_new::<1>(),
                                run_salt: None,
                            },
                        )));
                        prop_assert_eq!(classify_terminal_view(sst.view()), Some(TerminalViewOutcome::Halted(HaltKind::Stuck)));
                        let bs_stuck = classify_budget_stop(sst.view(), &compiled, policy, StatePersistenceMode::Transient, &LoopProgress::default());
                        let is_bs_stuck = matches!(bs_stuck, BudgetStopDisposition::Halted(HaltKind::Stuck));
                        prop_assert!(is_bs_stuck);
                    }
                    // Empty unstarted state -> Idle
                    prop_assert_eq!(classify_terminal_view(empty_state.view()), Some(TerminalViewOutcome::Halted(HaltKind::Idle)));

                    // Synthetic PlanFork InDoubt recovery via real Coordinator (lines 268-271, 314, 326-330, 590-604)!
                    if let Ok(init_ctx) = Context::try_new(vec!["fork".to_owned()]) {
                        let mut coord = Coordinator::with_context_sink(
                            InMemoryEventLogStore::new(),
                            symbiote_atlas::InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            IdlePropWorker,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            ContextStore::new(),
                            NoopContextSink,
                        );
                        prop_assert!(coord.start_session(
                            SessionId::const_new::<1>(),
                            compiled.workflow().clone(),
                            init_ctx,
                            GuardTag::const_new::<1>(),
                        ).is_ok());
                        prop_assert!(coord.tick().is_ok()); // JobCreated (PlanFork)
                        prop_assert!(coord.tick().is_ok()); // JobSubmitted (PlanFork)
                        // In-flight cancel-requested job in classify_admitted_jobs (line 282)
                        prop_assert!(coord.request_cancel(JobId::const_new::<1>()).is_ok());
                        drop(classify_admitted_jobs(coord.view(), &compiled));
                        // Cancel-requested synthetic PlanFork marked InDoubt -> hits !record.is_cancel_requested() false (L268)!
                        prop_assert!(coord.mark_in_doubt(JobId::const_new::<1>()).is_ok());
                        drop(classify_admitted_jobs(coord.view(), &compiled));

                        // Two simultaneous in-flight external jobs under Transient persistence ->
                        // classify_budget_stop stranded.sort_by_key(|job| job.job_id) (execution.rs:490)!
                        if let Ok(init_ctx_par) = Context::try_new(vec!["par".to_owned()]) {
                            let mut c_par = Coordinator::with_context_sink(
                                InMemoryEventLogStore::new(),
                                symbiote_atlas::InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                                QueuePropWorker { reports: VecDeque::new() },
                                DeterministicEnv::new(),
                                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                                ContextStore::new(),
                                NoopContextSink,
                            );
                            prop_assert!(c_par.start_session(
                                SessionId::const_new::<1>(),
                                compiled.workflow().clone(),
                                init_ctx_par,
                                GuardTag::const_new::<1>(),
                            ).is_ok());
                            // Drive synthetic PlanFork JobId(1) to success, then submit BOTH parallel tasks JobId(2) and JobId(3)!
                            for _ in 0..8 {
                                prop_assert!(c_par.tick().is_ok());
                            }
                            let bs_two = classify_budget_stop(
                                c_par.view(),
                                &compiled,
                                *c_par.policy(),
                                StatePersistenceMode::Durable,
                                &LoopProgress::default(),
                            );
                            let is_two_stranded = matches!(bs_two, BudgetStopDisposition::Stranded(ref l) if l.len() == 2);
                            prop_assert!(is_two_stranded);
                        }

                        // Second coordinator: non-cancelled synthetic PlanFork in InDoubt -> step_synthetic_in_doubt_recovery_dyn!
                        if let Ok(init_ctx2) = Context::try_new(vec!["fork2".to_owned()]) {
                            let mut c2 = Coordinator::with_context_sink(
                                InMemoryEventLogStore::new(),
                                symbiote_atlas::InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                                IdlePropWorker,
                                DeterministicEnv::new(),
                                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                                ContextStore::new(),
                                NoopContextSink,
                            );
                            prop_assert!(c2.start_session(
                                SessionId::const_new::<1>(),
                                compiled.workflow().clone(),
                                init_ctx2,
                                GuardTag::const_new::<1>(),
                            ).is_ok());
                            prop_assert!(c2.tick().is_ok());
                            prop_assert!(c2.tick().is_ok());
                            prop_assert!(c2.mark_in_doubt(JobId::const_new::<1>()).is_ok());
                            // Synthetic in-doubt -> check_normal_in_doubt_halt returns Ok(()) (L918 false branch)!
                            let syn_halt_ok = check_normal_in_doubt_halt(c2.view(), &compiled, &mut |_| {}).is_ok();
                            prop_assert!(syn_halt_ok);
                            // Synthetic in-doubt -> unrecoverable_in_doubt_at_budget returns None (line 314)!
                            prop_assert!(unrecoverable_in_doubt_at_budget(c2.view(), &compiled, *c2.policy()).is_none());
                            // Tick 1: records retry evidence
                            let step1 = step_synthetic_in_doubt_recovery_dyn(&mut c2, &compiled);
                            prop_assert!(step1.is_ok_and(|o| o.is_some()));
                            // Tick 2: retries job (admits Fact::JobRetried!)
                            let step2 = step_synthetic_in_doubt_recovery_dyn(&mut c2, &compiled);
                            prop_assert!(step2.is_ok_and(|o| o.is_some()));
                            // Now Fact::JobRetried is in accepted log -> classify_admitted_jobs hits line 245!
                            drop(classify_admitted_jobs(c2.view(), &compiled));
                        }
                    }

                    // apply_tick_outcome: ReportRefused, ReportDropped, Blocked (overflow, Normal limit), Stuck, Idle!
                    let opts_ao = base_plan_options(pp);
                    let params = PlanLoopParams {
                        options: &opts_ao,
                        compiled: &compiled,
                        steps: steps.as_slice(),
                        effective_capacity: Capacity::const_new::<1>(),
                        max_ticks: MaxTicks::const_new::<10>(),
                        poll_ms: PollIntervalMs::const_new::<1>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<2>(),
                    };
                    if let (Ok(e1), Ok(blk_counts)) = (
                        EventId::try_new(1, 1),
                        BlockedCounts::try_new(
                            AdmissionCount::const_new::<1>(),
                            CreatedJobCount::const_new::<0>(),
                        ),
                    ) {
                        let mut counts = LoopProgress::default();
                        let mut consec = 0usize;
                        let mut lines = Vec::new();
                        let r_ref = apply_tick_outcome(
                            TickOutcome::ReportRefused {
                                id: e1,
                                reason: symbiote_runtime::ReportRefusalReason::RepeatedAcceptedId(e1),
                            },
                            empty_state.view(),
                            &params,
                            LoopMode::Normal,
                            &mut counts,
                            &mut consec,
                            &mut |_, _| Ok(()),
                            &mut |s| lines.push(s.to_owned()),
                        );
                        prop_assert!(r_ref.is_ok());

                        let r_drop = apply_tick_outcome(
                            TickOutcome::ReportDropped {
                                job: JobId::const_new::<1>(),
                                cause: ReportDropCause::NumberUsed {
                                    seq: symbiote_runtime::JobReportSeq::INITIAL,
                                    other_recorded: true,
                                },
                            },
                            empty_state.view(),
                            &params,
                            LoopMode::Normal,
                            &mut counts,
                            &mut consec,
                            &mut |_, _| Ok(()),
                            &mut |s| lines.push(s.to_owned()),
                        );
                        prop_assert!(r_drop.is_ok());

                        // Blocked hitting Normal blocked_limit
                        consec = 1;
                        let blk_lim = apply_tick_outcome(
                            TickOutcome::Blocked(blk_counts),
                            empty_state.view(),
                            &params,
                            LoopMode::Normal,
                            &mut counts,
                            &mut consec,
                            &mut |_, _| Ok(()),
                            &mut |s| lines.push(s.to_owned()),
                        );
                        let is_blk_err = matches!(blk_lim, Ok(Some(Err(_))));
                        prop_assert!(is_blk_err);

                        // Blocked hitting MAX_TOTAL_BLOCKED_POLLS overflow (lines 971-973)
                        counts.blocked_polls = BlockedPollCount::const_new::<10_000_000_000>();
                        let blk_ovf = apply_tick_outcome(
                            TickOutcome::Blocked(blk_counts),
                            empty_state.view(),
                            &params,
                            LoopMode::Normal,
                            &mut counts,
                            &mut consec,
                            &mut |_, _| Ok(()),
                            &mut |s| lines.push(s.to_owned()),
                        );
                        prop_assert!(blk_ovf.is_err());

                        // Stuck & Idle outcomes (lines 995-1000)
                        let r_stuck = apply_tick_outcome(
                            TickOutcome::Stuck(Vec::new()),
                            empty_state.view(),
                            &params,
                            LoopMode::Normal,
                            &mut counts,
                            &mut consec,
                            &mut |_, _| Ok(()),
                            &mut |s| lines.push(s.to_owned()),
                        );
                        prop_assert!(r_stuck.is_err());

                        let r_idle = apply_tick_outcome(
                            TickOutcome::Idle,
                            empty_state.view(),
                            &params,
                            LoopMode::Normal,
                            &mut counts,
                            &mut consec,
                            &mut |_, _| Ok(()),
                            &mut |s| lines.push(s.to_owned()),
                        );
                        prop_assert!(r_idle.is_err());
                    }
                }
            }
        }
    }
}

mod failure_retries {
    use super::super::tests::failure_retries::{
        check_backoff, check_budget, check_classes, check_frozen_clock, check_limit,
        check_not_done, check_parallel,
    };
    use super::PropPlanDir;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn resumes_tasks_that_had_not_started_at_a_signal(ms in 1u64..=60_000) {
            super::super::tests::failure_retries::check_resume_after_signal(&PropPlanDir::new()?.0, ms)?;
        }

        #[test]
        fn reports_a_provenance_error_while_draining_a_finished_job(oid in "[0-9a-f]{40}") {
            super::super::tests::failure_retries::check_interrupted_provenance(&PropPlanDir::new()?.0, &oid)?;
        }

        #[test]
        fn reports_a_drain_error_if_retry_evidence_cannot_be_saved(running in any::<bool>()) {
            let at = if running { "job_running" } else { "job_submitted" };
            super::super::tests::failure_retries::check_unsynced_interruption(&PropPlanDir::new()?.0, at)?;
        }

        #[test]
        fn resumes_a_failure_on_either_side_of_the_tick_limit(delta in "[a-z]{1,32}", poll in 30_001u16..=60_000) {
            for ticks in [3, 4] {
                check_budget(&PropPlanDir::new()?.0, ticks, &delta)?;
            }
            super::super::tests::failure_retries::check_drain(&PropPlanDir::new()?.0, poll)?;
        }

        #[cfg(feature = "sim")]
        #[test]
        fn retries_before_reporting_a_stranded_sibling(code in 1u8..=255) {
            for exhaust in [false, true] {
                super::super::tests::failure_retries::check_in_doubt(&PropPlanDir::new()?.0, code, exhaust)?;
            }
        }

        #[test]
        fn reports_both_the_limit_and_a_sibling_gate_trial(code in 1u8..=255) {
            super::super::tests::failure_retries::check_trial_and_limit(&PropPlanDir::new()?.0, code)?;
        }

        #[test]
        fn reports_the_limit_even_when_the_budget_expires(prose in "[A-Za-z]{1,32}") {
            super::super::tests::failure_retries::check_limit_during_drain(&PropPlanDir::new()?.0, &prose)?;
        }

        #[test]
        fn stops_waiting_on_a_frozen_clock(start in 0u64..=u64::MAX - 30_000) {
            check_frozen_clock(&PropPlanDir::new()?.0, start)?;
        }

        #[test]
        fn uses_elapsed_time_when_a_wait_returns_early_or_late(step in 1u64..50) {
            use super::super::tests::failure_retries::check_short_waits;
            let dir = PropPlanDir::new()?;
            check_short_waits(&dir.0, step)?;
            check_short_waits(&dir.0, step + 50)?;
        }

        #[test]
        fn uses_the_same_retry_times_for_every_poll_interval(poll in 1u16..=60_000) {
            check_classes();
            check_backoff(&PropPlanDir::new()?.0, poll)?;
        }

        #[test]
        fn wakes_for_a_retry_while_polling_a_sibling(poll in 5_000u16..=60_000) {
            super::super::tests::failure_retries::check_siblings(&PropPlanDir::new()?.0, poll)?;
        }

        #[cfg(feature = "sim")]
        #[test]
        fn counts_fork_recovery_separately_from_failed_attempts(code in 1u8..=255) {
            super::super::tests::failure_retries::check_fork_resume(&PropPlanDir::new()?.0, code)?;
        }

        #[cfg(feature = "sim")]
        #[test]
        fn resumes_exactly_once_after_a_pause_is_cut_short(ms in 1u64..=29_999) {
            use super::super::tests::failure_retries::check_stopped_wait;
            check_stopped_wait(&PropPlanDir::new()?.0, ms, true)?;
            check_stopped_wait(&PropPlanDir::new()?.0, ms + 30_000, false)?;
        }

        #[test]
        fn retries_exactly_once_after_a_failed_log_sync(delta in "[a-z]{1,64}") {
            for on_resume in [false, true] {
                super::super::tests::failure_retries::check_unsynced_retry(&PropPlanDir::new()?.0, &delta, on_resume)?;
            }
        }

        #[test]
        fn retries_only_failed_steps(code in 1u8..=255, prose in "[A-Za-z]{1,32}") {
            check_parallel(&PropPlanDir::new()?.0, code)?;
            check_limit(&PropPlanDir::new()?.0, &prose)?;
            check_not_done(&PropPlanDir::new()?.0, &prose)?;
        }

        #[cfg(feature = "sim")]
        #[test]
        fn preserves_the_queued_attempt_and_its_result_after_a_crash(delta in "[a-z]{1,64}") {
            super::super::tests::failure_retries::check_queued_retry(&PropPlanDir::new()?.0, &delta)?;
        }
    }
}

mod gate_trials {
    use super::super::tests::gate_trials::{
        check_failed_work, check_first_attempt, check_gate_in_worktree, check_limits,
        check_refusals, check_retry, check_trial_binding,
    };
    use super::PropPlanDir;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn trials_share_the_transition_budget_with_work(tasks in 54usize..=64) {
            check_limits(&PropPlanDir::new()?.0, tasks)?;
        }

        #[test]
        fn only_a_nonzero_exit_enables_work(
            code in 1u8..=255,
            message in "regression_[A-Za-z0-9]{1,48}",
            seconds in 1u16..=3600,
        ) {
            let dir = PropPlanDir::new()?;
            check_first_attempt(&dir.0, code, &message)?;
            check_retry(&dir.0, code)?;
            check_failed_work(&dir.0, code)?;
            check_gate_in_worktree(&dir.0, seconds)?;
            check_refusals(&dir.0, seconds)?;
            check_trial_binding(&dir.0, seconds)?;
            #[cfg(feature = "sim")]
            super::super::tests::gate_trials::check_deadline(&dir.0, seconds)?;
        }
    }
}
