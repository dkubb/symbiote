use core::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_adapter_cli::{FakeProcessRunner, ThreadedProcessSpawner};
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
                let out = execute_plan_with_spawner(
                    &case_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    std::thread::sleep,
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
        fn decodes_v0_v1_v2_and_fails_closed_for_omitted_v1_capacity_over_max_and_future_versions(
            raw in prop::option::of(prop_oneof![
                Just(0u64),
                Just(1u64),
                Just(2u64),
                3u64..=100u64,
                any::<u64>(),
            ]),
            cap in prop::option::of(1usize..=96),
        ) {
            use symbiote_runtime::{FormatVersion, PersistedArtifactKind};

            let p = Path::new("plan_bindings.json");
            let cap_fragment = cap.map_or_else(String::new, |c| format!(r#","capacity":{c}"#));
            let json = match raw {
                None => format!(r#"{{"filter":"runnable"{cap_fragment},"bindings":[]}}"#),
                Some(v) if v <= 2 => format!(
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
                            Err(crate::session::AppError::InvalidConfig { field: "capacity", .. })
                        );
                        prop_assert!(is_cap_err);
                    }
                    _ => {
                        prop_assert!(res.is_ok());
                        if let Ok(b) = res {
                            prop_assert_eq!(b.format_version, FormatVersion::LEGACY_V0);
                            prop_assert_eq!(b.run_config.capacity().as_usize(), cap.unwrap_or(1));
                        }
                    }
                },
                Some(v @ (1 | 2)) => match cap {
                    None => {
                        let is_cap_err = matches!(
                            res,
                            Err(crate::session::AppError::InvalidConfig { field: "capacity", .. })
                        );
                        prop_assert!(is_cap_err);
                    }
                    Some(c) if c > usize::from(crate::cli::MAX_PLAN_CAPACITY) => {
                        let is_cap_err = matches!(
                            res,
                            Err(crate::session::AppError::InvalidConfig { field: "capacity", .. })
                        );
                        prop_assert!(is_cap_err);
                    }
                    Some(c) => {
                        prop_assert!(res.is_ok());
                        if let Ok(b) = res {
                            let expected_ver =
                                if v == 1 { FormatVersion::V1 } else { FormatVersion::CURRENT };
                            prop_assert_eq!(b.format_version, expected_ver);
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
                pass_env: Vec::new(),
                pass_secret_env: Vec::new(),
                gate_loop: None,
            };
            prop_assert_eq!(cfg.scheduler_policy().capacity(), cap_a);
            prop_assert_eq!(cfg.verify_structural_match(&cfg), Ok(()));

            let typed = super::super::PersistedRunConfig::Typed(cfg.clone());
            prop_assert_eq!(typed.capacity(), cap_a);
            prop_assert_eq!(typed.resolve_for_resume(&cfg, PlanCapacity::Default, &[]), Ok(cfg.clone()));
            let explicit_res = typed.resolve_for_resume(&cfg, PlanCapacity::Explicit(cap_b), &[]);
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
                    pass_env: Vec::new(),
                    pass_secret_env: Vec::new(),
                },
            );
            prop_assert_eq!(
                legacy_omitted.resolve_for_resume(&cfg, PlanCapacity::Default, &[abs_task]),
                Ok(cfg.clone())
            );
            let is_rel_err = matches!(
                legacy_omitted.resolve_for_resume(&cfg, PlanCapacity::Default, &[rel_task]),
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
                    pass_env: Vec::new(),
                    pass_secret_env: Vec::new(),
                },
            );
            let with_base_res = legacy_with_base.resolve_for_resume(&cfg, PlanCapacity::Default, &[]);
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
                ThreadedProcessSpawner::new(r1),
                std::thread::sleep,
                |_| {},
            );
            let is_resumable = matches!(
                first,
                Err(crate::session::AppError::TickBudgetExceeded {
                    resumability: crate::session::BudgetStopResumability::Resumable,
                    ..
                })
            );
            prop_assert!(is_resumable);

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
            prop_assert!(validated.require_verified_contexts().is_err());

            let Ok(status) = crate::status::inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("status unexpectedly errored"));
            };
            prop_assert_eq!(status.disposition, crate::status::StatusDisposition::Corrupt);

            let resume_opts = RunPlanOptions {
                resume: ResumeMode::Resume,
                max_ticks: MaxTicks::const_new::<32>(),
                ..fresh
            };
            let resumed = execute_plan_with_spawner(
                &resume_opts,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                std::thread::sleep,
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
