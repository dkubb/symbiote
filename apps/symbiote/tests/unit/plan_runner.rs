#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use serde_json::{Value, json};
use symbiote_adapter_cli::{
    CliExecutionMode, CommandSpec, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput,
    ProcessRunner, ProcessSpawner, SpawnedProcess, ThreadedProcessSpawner,
};
use symbiote_plan::PlanStepKind;
use symbiote_scheduler::Capacity;

use crate::execute_plan_with_spawner_and_clock;

use super::{
    BlockedPollCount, BoundedListError, CompiledStepList, InDoubtJobList, InDoubtJobSummary,
    MAX_COMPILED_STEPS, MAX_TOTAL_BLOCKED_POLLS, PlanExecutionOutput, PlanLoopParams,
    SyntheticStepPresence, build_plan_router, compiled_binding_for_job, execute_plan_with_ports,
    execute_plan_with_spawner_clock_and_temp_id, finalize_plan_summary_dyn,
    format_completed_ndjson, format_fact_progress_ndjson,
    format_fact_progress_ndjson_with_diagnostic, format_halted_ndjson,
    format_in_doubt_halted_ndjson, format_report_dropped_ndjson, format_report_refused_ndjson,
    format_session_recovered_ndjson, load_and_compile_plan, validate_concurrent_write_workdirs,
};

fn execute_plan_with_spawner<S, P, O>(
    options: &RunPlanOptions,
    spawner: S,
    sleep: P,
    progress: O,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    P: FnMut(core::time::Duration),
    O: FnMut(&str),
{
    execute_plan_with_spawner_and_clock(
        options,
        spawner,
        Arc::new(symbiote_runtime::ManualClock::new()),
        sleep,
        progress,
    )
}

struct SteppingTestClock {
    clock: Arc<symbiote_runtime::ManualClock>,
    step_ms: u64,
    calls: std::sync::atomic::AtomicUsize,
}

impl SteppingTestClock {
    fn new(clock: Arc<symbiote_runtime::ManualClock>, step_ms: u64) -> Self {
        Self { clock, step_ms, calls: std::sync::atomic::AtomicUsize::new(0) }
    }
}

impl symbiote_runtime::ClockPort for SteppingTestClock {
    fn now(&self) -> symbiote_runtime::MonotonicInstant {
        let idx = self.calls.fetch_add(1, Ordering::AcqRel);
        assert!(idx < 10_000, "runner polled the clock without making progress");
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
use crate::cli::{
    CatalogMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks, OutputFormat,
    PlanCapacity, PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode, RunPlanOptions,
    StateDirPath,
};
use crate::session::{
    AppError, BudgetStopResumability, EXIT_CODE_FAILURE, EXIT_CODE_RESUMABLE_STOP, HaltKind,
};

static PLAN_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_PLAN_DIR_ATTEMPTS: usize = 64;

struct TempPlanDir {
    path: PathBuf,
}

impl TempPlanDir {
    fn new(label: &str) -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), label, &PLAN_TEST_COUNTER, MAX_PLAN_DIR_ATTEMPTS)
    }

    fn create_in(
        base: &Path,
        label: &str,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-app-plan-{label}-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "failed to create exclusive temp plan dir under `{}` after {max_attempts} attempts",
                base.display()
            ),
        ))
    }

    fn write_plan(&self, name: &str, content: &str) -> Option<PlanPath> {
        let file_path = self.path.join(name);
        fs::write(&file_path, content).ok()?;
        PlanPath::try_new(file_path.to_str()?.to_owned()).ok()
    }

    fn state_dir(&self, name: &str) -> Option<StateDirPath> {
        StateDirPath::try_new(self.path.join(name).to_str()?.to_owned()).ok()
    }
}

impl Drop for TempPlanDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn agy_ok(delta: &str) -> String {
    json!({
        "status": "SUCCESS",
        "structured_output": { "outcome": 1, "context_delta": [delta] }
    })
    .to_string()
}

fn base_options(plan_path: PlanPath) -> RunPlanOptions {
    RunPlanOptions {
        plan_path,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: crate::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: None,
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<256>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    }
}

const DIAMOND_PLAN_YAML: &str = "\
tasks:
- id: T-DONE
  title: Already finished prerequisite
  status: completed
- id: T-LEFT
  title: Left parallel branch
  description: Implement left module
  status: pending
  depends_on:
  - T-DONE
  git_branch: dkubb/add/left
- id: T-RIGHT
  title: Right parallel branch
  description: Implement right module
  status: pending
  depends_on:
  - T-DONE
  git_branch: dkubb/add/right
- id: T-JOIN
  title: Final integration task
  description: Combine left and right outputs
  status: pending
  depends_on:
  - T-LEFT
  - T-RIGHT
";

#[derive(Clone)]
struct BarrierParallelRunner {
    barrier: Arc<Barrier>,
    recorded: Arc<Mutex<Vec<CommandSpec>>>,
}

impl ProcessRunner for BarrierParallelRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if let Ok(mut guard) = self.recorded.lock() {
            guard.push(spec.clone());
        }
        let payload = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
        let tag = if payload.contains("`T-LEFT`") {
            let _ = self.barrier.wait();
            "left-done"
        } else if payload.contains("`T-RIGHT`") {
            let _ = self.barrier.wait();
            "right-done"
        } else {
            "join-done"
        };
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, agy_ok(tag), String::new()))
    }
}

struct HangingHandle;

impl SpawnedProcess for HangingHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

struct HangingSpawner;

impl ProcessSpawner for HangingSpawner {
    type Handle = HangingHandle;

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        Ok(HangingHandle)
    }
}

mod blocked_poll_count {
    use super::*;

    mod checked_increment {
        use super::*;

        #[test]
        fn advances_within_domain_and_fails_closed_at_domain_cap() {
            assert_eq!(BlockedPollCount::default(), BlockedPollCount::ZERO);
            assert_eq!(
                BlockedPollCount::ZERO.checked_increment().map(BlockedPollCount::as_u64),
                Some(1)
            );
            assert_eq!(
                BlockedPollCount::const_new::<1_000_002>()
                    .checked_increment()
                    .map(BlockedPollCount::as_u64),
                Some(1_000_003)
            );
            assert_eq!(
                BlockedPollCount::const_new::<{ MAX_TOTAL_BLOCKED_POLLS - 1 }>()
                    .checked_increment()
                    .map(BlockedPollCount::as_u64),
                Some(MAX_TOTAL_BLOCKED_POLLS)
            );
            assert_eq!(
                BlockedPollCount::const_new::<MAX_TOTAL_BLOCKED_POLLS>().checked_increment(),
                None
            );
        }

        #[test]
        fn fails_closed_in_apply_tick_outcome_when_blocked_poll_count_overflows() {
            let checked = (|| -> Option<()> {
                let tmp = TempPlanDir::new("blocked-poll-overflow").ok()?;
                let plan_path = tmp.write_plan(
                    "single.yaml",
                    "tasks:\n- id: T-CAP\n  title: Capped\n  status: pending\n",
                )?;
                let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
                let opts = base_options(plan_path);
                let cfg = crate::session::build_cli_provider_config(
                    opts.provider.to_cli_provider_kind(),
                    None,
                    symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                    &crate::cli::CliEnvPassthrough::empty(),
                );
                let worker = symbiote_adapter_cli::ConcurrentCliWorkerPort::with_clock(
                    cfg,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    symbiote_runtime::ManualClock::new(),
                    Vec::new(),
                );
                let coord = symbiote_runtime::Coordinator::with_context_sink(
                    symbiote_runtime::InMemoryEventLogStore::new(),
                    symbiote_atlas::InMemoryPatternCatalog::<
                        symbiote_kernel::CapabilityId,
                        symbiote_petri::GuardTag,
                    >::new(),
                    worker,
                    symbiote_runtime::DeterministicEnv::new(),
                    symbiote_scheduler::SchedulerPolicy::new(
                        opts.capacity.resolve_fresh(),
                        symbiote_scheduler::CausalFifoRanker,
                    ),
                    symbiote_context::ContextStore::<String>::new(),
                    symbiote_runtime::NoopContextSink,
                );
                let params = PlanLoopParams {
                    options: &opts,
                    compiled: &compiled,
                    steps: &[],
                    effective_capacity: opts.capacity.resolve_fresh(),
                    max_ticks: opts.max_ticks,
                    poll_ms: opts.poll_ms,
                    max_blocked_polls: opts.max_blocked_polls,
                };
                let mut counts = crate::plan_runner::execution::LoopProgress::default();
                counts.blocked_polls = BlockedPollCount::const_new::<MAX_TOTAL_BLOCKED_POLLS>();
                let mut consecutive = 0;
                let blocked_counts = symbiote_runtime::BlockedCounts::try_new(
                    symbiote_scheduler::AdmissionCount::const_new::<1>(),
                    symbiote_scheduler::CreatedJobCount::const_new::<0>(),
                )
                .ok()?;
                let err = crate::plan_runner::execution::apply_tick_outcome(
                    symbiote_runtime::TickOutcome::Blocked(blocked_counts),
                    coord.view(),
                    &params,
                    crate::plan_runner::execution::LoopMode::Normal,
                    &mut counts,
                    &mut consecutive,
                    &mut |_, _| Ok(()),
                    &mut |_| {},
                );
                assert!(matches!(err, Err(AppError::InvalidConfig { field: "blocked_polls", .. })));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod bounded_types {
    use super::*;

    #[test]
    fn clones_and_defaults_bounded_lists() {
        assert!(CompiledStepList::default().is_empty());
        assert_eq!(CompiledStepList::default().clone(), CompiledStepList::default());
        assert!(InDoubtJobList::default().is_empty());
        assert_eq!(InDoubtJobList::default().clone(), InDoubtJobList::default());
        let sample_in_doubt = InDoubtJobSummary {
            job_id: symbiote_kernel::JobId::const_new::<1>(),
            scope_id: symbiote_kernel::ROOT_SCOPE_ID,
            transition_id: symbiote_petri::TransitionId::const_new::<1>(),
            task_id: None,
        };
        assert_eq!(sample_in_doubt.clone(), sample_in_doubt);
    }

    #[test]
    fn validates_synthetic_presence_and_bounded_list_caps() {
        assert_eq!(
            SyntheticStepPresence::members(),
            &[SyntheticStepPresence::Absent, SyntheticStepPresence::Present]
        );
        assert!(!SyntheticStepPresence::Absent.is_present());
        assert!(SyntheticStepPresence::Present.is_present());
        assert_eq!(SyntheticStepPresence::from_present(false), SyntheticStepPresence::Absent);
        assert_eq!(SyntheticStepPresence::from_present(true), SyntheticStepPresence::Present);

        let err = BoundedListError { actual: 65, max: 64 };
        assert_eq!(err.actual(), 65);
        assert_eq!(err.max(), 64);
        assert!(err.to_string().contains("65"));

        assert!(CompiledStepList::default().is_empty());
        let dummy = super::super::CompiledStepSummary::PlanFork {
            transition_id: symbiote_petri::TransitionId::const_new::<1>(),
        };
        assert_eq!(dummy.capability_id(), symbiote_plan::CAP_PLAN_FORK);
        assert_eq!(dummy.kind(), PlanStepKind::PlanFork);
        assert_eq!(dummy.task(), None);
        assert_eq!(dummy.joined_leaves(), None);
        assert_eq!(dummy.task_id(), None);
        assert_eq!(dummy.title(), None);
        assert_eq!(dummy.status(), None);
        assert_eq!(dummy.depends_on(), &[]);
        assert_eq!(dummy.git_branch(), None);
        assert_eq!(dummy.working_dir(), None);
        assert!(CompiledStepList::try_new(vec![dummy; MAX_COMPILED_STEPS + 1]).is_err());

        if let (Ok(t1), Ok(t2), Ok(title), Ok(branch), Ok(dir)) = (
            symbiote_plan::TaskId::try_new("T-1".to_owned()),
            symbiote_plan::TaskId::try_new("T-2".to_owned()),
            symbiote_plan::TaskTitle::try_new("Build".to_owned()),
            symbiote_plan::TaskBranch::try_new("dkubb/add/t1".to_owned()),
            symbiote_adapter_cli::WorkingDir::try_new(".".to_owned()),
        ) && let (Ok(bound), Ok(leaves)) = (
            symbiote_plan::BoundTask::try_from_plan_task(
                symbiote_kernel::CapabilityId::const_new::<1001>(),
                &symbiote_plan::PlanTask::new(
                    t1.clone(),
                    title.clone(),
                    symbiote_plan::TaskStatus::Pending,
                )
                .with_depends_on(vec![t2.clone()])
                .with_git_branch(branch.clone()),
            ),
            symbiote_plan::JoinedLeaves::try_new(vec![t1.clone(), t2.clone()]),
        ) {
            let task_step = super::super::CompiledStepSummary::Task {
                transition_id: symbiote_petri::TransitionId::const_new::<2>(),
                task: bound.clone(),
                working_dir: dir.clone(),
            };
            assert_eq!(
                task_step.capability_id(),
                symbiote_kernel::CapabilityId::const_new::<1001>()
            );
            assert_eq!(task_step.kind(), PlanStepKind::Task);
            assert_eq!(task_step.task(), Some(&bound));
            assert_eq!(task_step.joined_leaves(), None);
            assert_eq!(task_step.task_id(), Some(&t1));
            assert_eq!(task_step.title(), Some(&title));
            assert_eq!(task_step.status(), Some(symbiote_plan::TaskStatus::Pending));
            assert_eq!(task_step.depends_on(), core::slice::from_ref(&t2));
            assert_eq!(task_step.git_branch(), Some(&branch));
            assert_eq!(task_step.working_dir(), Some(&dir));

            let join_step = super::super::CompiledStepSummary::PlanJoin {
                transition_id: symbiote_petri::TransitionId::const_new::<3>(),
                leaves: leaves.clone(),
            };
            assert_eq!(join_step.capability_id(), symbiote_plan::CAP_PLAN_JOIN);
            assert_eq!(join_step.kind(), PlanStepKind::PlanJoin);
            assert_eq!(join_step.task(), None);
            assert_eq!(join_step.joined_leaves(), Some(&leaves));
            assert_eq!(join_step.task_id(), None);
            assert_eq!(join_step.title(), None);
            assert_eq!(join_step.status(), None);
            assert_eq!(join_step.depends_on(), &[t1, t2]);
            assert_eq!(join_step.git_branch(), None);
            assert_eq!(join_step.working_dir(), None);
        }

        assert!(InDoubtJobList::default().is_empty());
        let in_doubt_entry = InDoubtJobSummary {
            job_id: symbiote_kernel::JobId::const_new::<1>(),
            scope_id: symbiote_kernel::ROOT_SCOPE_ID,
            transition_id: symbiote_petri::TransitionId::const_new::<1>(),
            task_id: symbiote_plan::TaskId::try_new("T-1".to_owned()).ok(),
        };
        let ok_list = InDoubtJobList::try_new(vec![in_doubt_entry.clone()]);
        assert_eq!(ok_list.as_ref().map(|l| l.as_slice().len()), Ok(1));
        assert!(
            InDoubtJobList::try_new(vec![
                in_doubt_entry;
                symbiote_event_log::DEFAULT_MAX_EVENTS + 1
            ])
            .is_err()
        );
    }
}

mod compiled_binding_for_job {
    use super::*;

    #[test]
    fn requires_root_scope_and_matching_capability() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("scope-binding").ok()?;
            let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let root = symbiote_kernel::ROOT_SCOPE_ID;
            let child = symbiote_kernel::ScopeInstanceId::const_new::<2>();
            let t_fork = symbiote_petri::TransitionId::const_new::<1>();
            let t_left = symbiote_petri::TransitionId::const_new::<2>();
            let t_spliced = symbiote_petri::TransitionId::const_new::<99>();

            let fork_binding = compiled_binding_for_job(&compiled, root, t_fork, None)?;
            assert_eq!(fork_binding.kind(), PlanStepKind::PlanFork);
            assert_eq!(
                compiled_binding_for_job(
                    &compiled,
                    root,
                    t_fork,
                    Some(fork_binding.capability_id()),
                ),
                Some(fork_binding)
            );
            assert_eq!(
                compiled_binding_for_job(
                    &compiled,
                    root,
                    t_fork,
                    Some(symbiote_kernel::CapabilityId::const_new::<9001>()),
                ),
                None
            );

            let left_binding = compiled_binding_for_job(&compiled, root, t_left, None)?;
            assert_eq!(left_binding.kind(), PlanStepKind::Task);
            assert_eq!(left_binding.task_id().map(symbiote_plan::TaskId::as_str), Some("T-LEFT"));
            assert_eq!(
                compiled_binding_for_job(
                    &compiled,
                    root,
                    t_left,
                    Some(left_binding.capability_id()),
                ),
                Some(left_binding)
            );

            // Spliced root transition absent from compiled workflow returns None.
            assert_eq!(compiled_binding_for_job(&compiled, root, t_spliced, None), None);

            // Child scopes never match root compiled bindings, even with identical IDs.
            assert_eq!(compiled_binding_for_job(&compiled, child, t_fork, None), None);
            assert_eq!(
                compiled_binding_for_job(
                    &compiled,
                    child,
                    t_fork,
                    Some(fork_binding.capability_id()),
                ),
                None
            );
            assert_eq!(
                compiled_binding_for_job(
                    &compiled,
                    child,
                    t_left,
                    Some(left_binding.capability_id()),
                ),
                None
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_fact_progress_ndjson {
    use super::*;

    #[test]
    fn attributes_root_job_created_and_omits_binding_for_child_scope() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("ndjson-scope").ok()?;
            let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let e1 = symbiote_event_log::EventId::try_new(1, 1).ok()?;
            let tok = symbiote_kernel::KernelToken::new(
                e1,
                symbiote_context::ContextId::const_new::<1>(),
                symbiote_petri::GuardTag::const_new::<1>(),
            );
            let mut log = symbiote_event_log::EventLog::new();
            let cases = [
                (1u64, 1u64, 1u16, Value::String("plan_fork".to_owned()), Value::Null),
                (
                    2u64,
                    1u64,
                    2u16,
                    Value::String("task".to_owned()),
                    Value::String("T-LEFT".to_owned()),
                ),
                (3u64, 2u64, 1u16, Value::Null, Value::Null),
                (4u64, 3u64, 1u16, Value::Null, Value::Null),
            ];

            for (seq, scope_raw, tr_raw, expected_kind, expected_task) in cases {
                let event_id = symbiote_event_log::EventId::try_new(1, seq).ok()?;
                let fact = log
                    .restore_accepted(
                        event_id,
                        symbiote_kernel::Fact::JobCreated {
                            scope: symbiote_kernel::ScopeInstanceId::try_from_u64(scope_raw)?,
                            revision: symbiote_kernel::INITIAL_REVISION_ID,
                            job: symbiote_kernel::JobId::try_from_u64(seq)?,
                            transition: symbiote_petri::TransitionId::try_from_u16(tr_raw)?,
                            input_tokens: vec![(symbiote_petri::PortKind::Dependency, tok)],
                            causes: vec![],
                        },
                    )
                    .ok()?;
                let parsed: Value =
                    serde_json::from_str(&format_fact_progress_ndjson(&fact, &compiled)).ok()?;
                assert_eq!(parsed["format_version"], 1);
                assert_eq!(parsed["scope_id"], scope_raw);
                assert_eq!(parsed["transition_id"], tr_raw);
                assert_eq!(parsed.get("step_kind"), Some(&expected_kind));
                assert_eq!(parsed.get("task_id"), Some(&expected_task));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn lifecycle_ndjson_helpers_match_checked_in_v1_golden_fixture() {
        let checked = (|| -> Option<()> {
            let golden_lines: Vec<&str> =
                include_str!("../fixtures/run_plan_ndjson_v1.jsonl").lines().collect();
            assert_eq!(golden_lines.len(), 30);

            let e19 = symbiote_event_log::EventId::try_new(1, 19).ok()?;
            let in_doubt = InDoubtJobList::try_new(vec![InDoubtJobSummary {
                job_id: symbiote_kernel::JobId::const_new::<1>(),
                scope_id: symbiote_kernel::ROOT_SCOPE_ID,
                transition_id: symbiote_petri::TransitionId::const_new::<1>(),
                task_id: Some(symbiote_plan::TaskId::from_str("T-1").ok()?),
            }])
            .ok()?;

            let actual = [
                format_report_refused_ndjson(e19, "duplicate event id"),
                format_report_dropped_ndjson(
                    symbiote_kernel::JobId::const_new::<1>(),
                    &symbiote_runtime::ReportDropCause::NumberUsed {
                        seq: symbiote_runtime::JobReportSeq::INITIAL,
                        other_recorded: true,
                    },
                ),
                format_session_recovered_ndjson(symbiote_kernel::SessionId::const_new::<1>(), 6),
                format_completed_ndjson(symbiote_kernel::SessionId::const_new::<1>(), 4, 0, 6),
                format_halted_ndjson(crate::session::HaltKind::Stuck),
                format_in_doubt_halted_ndjson(&in_doubt),
                crate::format_interrupted_ndjson(
                    &crate::InterruptResumability::Clean(BudgetStopResumability::Resumable),
                    &[in_doubt[0].job_id],
                ),
                crate::format_interrupted_ndjson(
                    &crate::InterruptResumability::Clean(BudgetStopResumability::Transient),
                    &[],
                ),
                crate::format_interrupted_ndjson(
                    &crate::InterruptResumability::ReconcileRequired,
                    &[in_doubt[0].job_id],
                ),
            ];
            for (rendered, expected) in actual.iter().zip(&golden_lines[18..27]) {
                assert_eq!(rendered, expected);
                let parsed: Value = serde_json::from_str(rendered).ok()?;
                assert_eq!(parsed["format_version"], 1);
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_fact_progress_ndjson_with_diagnostic {
    use symbiote_adapter_cli::{
        CliFailureClass, CliFailureDiagnostic, CliFailureSummary, ExitCode,
    };
    use symbiote_kernel::FailureKind;

    use super::*;

    #[test]
    fn formats_job_failed_with_defaults_and_structured_cli_diagnostics() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("ndjson-fail-diag").ok()?;
            let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let mut log = symbiote_event_log::EventLog::new();

            // Every FailureKind emits fallback failure_class, diagnostic, and null exit_code.
            for (seq, reason, expected_diag) in [
                (1u64, FailureKind::CapabilityError, "target capability returned a runtime error"),
                (2u64, FailureKind::ValidationRejected, "job rejected by validation rules"),
                (3u64, FailureKind::TimedOut, "execution exceeded timeout bound"),
                (4u64, FailureKind::Cancelled, "execution terminated due to cancellation"),
            ] {
                let id = symbiote_event_log::EventId::try_new(1, seq).ok()?;
                let accepted = log
                    .restore_accepted(
                        id,
                        symbiote_kernel::Fact::JobFailed {
                            job: symbiote_kernel::JobId::const_new::<1>(),
                            reason,
                            causes: vec![],
                        },
                    )
                    .ok()?;
                let val: Value = serde_json::from_str(
                    &format_fact_progress_ndjson_with_diagnostic(&accepted, &compiled, None),
                )
                .ok()?;
                assert_eq!(val["format_version"], 1);
                assert_eq!(val["event"], "job_failed");
                assert_eq!(val["reason"], reason.as_str());
                assert_eq!(val["failure_class"], reason.as_str());
                assert_eq!(val["diagnostic"], expected_diag);
                assert_eq!(val["exit_code"], Value::Null);
            }

            // Attached ProcessExit diagnostic surfaces failure_class, summary, and exit_code.
            let e5 = symbiote_event_log::EventId::try_new(1, 5).ok()?;
            let failed = log
                .restore_accepted(
                    e5,
                    symbiote_kernel::Fact::JobFailed {
                        job: symbiote_kernel::JobId::const_new::<9>(),
                        reason: FailureKind::CapabilityError,
                        causes: vec![],
                    },
                )
                .ok()?;
            let detail = CliFailureSummary::try_new("exit code 2: bad flag".to_owned()).ok()?;
            let exit_diag = CliFailureDiagnostic::try_new(
                CliFailureClass::ProcessExit,
                Some(ProcessExit::Exited(ExitCode::const_new::<2>())),
                Some(detail),
            )
            .ok()?;
            let exit_val: Value = serde_json::from_str(
                &format_fact_progress_ndjson_with_diagnostic(&failed, &compiled, Some(&exit_diag)),
            )
            .ok()?;
            assert_eq!(exit_val["format_version"], 1);
            assert_eq!(exit_val["event"], "job_failed");
            assert_eq!(exit_val["job_id"], 9);
            assert_eq!(exit_val["reason"], "capability_error");
            assert_eq!(exit_val["failure_class"], "process_exit");
            assert_eq!(exit_val["diagnostic"], "exit code 2: bad flag");
            assert_eq!(exit_val["exit_code"], 2);

            // Signaled process exit emits null exit_code with signaled summary.
            let sig_diag = CliFailureDiagnostic::try_new(
                CliFailureClass::ProcessExit,
                Some(ProcessExit::Signaled),
                None,
            )
            .ok()?;
            let sig_val: Value = serde_json::from_str(
                &format_fact_progress_ndjson_with_diagnostic(&failed, &compiled, Some(&sig_diag)),
            )
            .ok()?;
            assert_eq!(sig_val["format_version"], 1);
            assert_eq!(sig_val["failure_class"], "process_exit");
            assert_eq!(sig_val["exit_code"], Value::Null);
            assert_eq!(sig_val["diagnostic"], CliFailureClass::ProcessExit.default_summary());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod build_plan_router {
    use super::*;

    #[test]
    fn resolves_relative_git_worktree_path_against_plan_directory() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("rel-worktree").ok()?;
            let nested = tmp.path.join("a");
            let rel_wt = nested.join("wt-1");
            fs::create_dir_all(&rel_wt).ok()?;
            let plan_file = nested.join("plan.yaml");
            let yaml = "\
tasks:
- id: T-REL
  title: Relative worktree task
  status: pending
  git_worktree_path: wt-1
";
            fs::write(&plan_file, yaml).ok()?;
            let plan_path = PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;

            let (router, dry_steps) =
                build_plan_router(&plan_path, &compiled, ExecutionMode::DryRun).ok()?;
            let canon_rel_wt = fs::canonicalize(&rel_wt).ok()?;
            assert_eq!(
                dry_steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                canon_rel_wt.to_str()
            );
            let root_key = symbiote_adapter_cli::TaskRouteKey::root(
                dry_steps[0].transition_id(),
                dry_steps[0].capability_id(),
            );
            let child_key = symbiote_adapter_cli::TaskRouteKey::new(
                symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                dry_steps[0].transition_id(),
                dry_steps[0].capability_id(),
            );
            let spliced_key = symbiote_adapter_cli::TaskRouteKey::root(
                symbiote_petri::TransitionId::const_new::<99>(),
                dry_steps[0].capability_id(),
            );
            assert!(router.get(root_key).is_some());
            assert_eq!(router.get(child_key), None);
            assert_eq!(router.get(spliced_key), None);

            let (_, exec_steps) =
                build_plan_router(&plan_path, &compiled, ExecutionMode::Execute).ok()?;
            assert_eq!(
                exec_steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                canon_rel_wt.to_str()
            );

            // Bare filename without parent pins canonical current directory instead of `.`.
            let bare_plan = PlanPath::try_new("plan.yaml".to_owned()).ok()?;
            let (_, bare_steps) =
                build_plan_router(&bare_plan, &compiled, ExecutionMode::DryRun).ok()?;
            let expected_bare = fs::canonicalize(".").ok()?.join("wt-1");
            assert_eq!(
                bare_steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                expected_bare.to_str()
            );

            // Missing plan parent succeeds in DryRun via absolute path and fails closed in Execute.
            let missing_plan =
                PlanPath::try_new(tmp.path.join("no-such-parent/plan.yaml").to_str()?.to_owned())
                    .ok()?;
            assert!(build_plan_router(&missing_plan, &compiled, ExecutionMode::DryRun).is_ok());
            assert!(matches!(
                build_plan_router(&missing_plan, &compiled, ExecutionMode::Execute),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

pub(super) mod execute_plan_with_spawner_and_clock {
    use std::thread::sleep;

    use super::*;

    #[test]
    fn parses_blocked_poll_count_and_synthetic_step_presence_serde_bounds() {
        assert_eq!(BlockedPollCount::from_str("0").map(BlockedPollCount::into_inner), Ok(0));
        assert_eq!(
            BlockedPollCount::from_str(&MAX_TOTAL_BLOCKED_POLLS.to_string())
                .map(BlockedPollCount::into_inner),
            Ok(MAX_TOTAL_BLOCKED_POLLS)
        );
        assert!(BlockedPollCount::from_str(&(MAX_TOTAL_BLOCKED_POLLS + 1).to_string()).is_err());
        assert!(BlockedPollCount::from_str("not-a-number").is_err());

        for variant in SyntheticStepPresence::members() {
            let encoded = serde_json::to_string(variant);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                let decoded: Result<SyntheticStepPresence, _> = serde_json::from_str(&json);
                assert_eq!(decoded.ok(), Some(*variant));
            }
        }
        let invalid_str: Result<SyntheticStepPresence, _> = serde_json::from_str("\"unknown\"");
        assert!(invalid_str.is_err());
        let non_string: Result<SyntheticStepPresence, _> = serde_json::from_str("123");
        assert!(non_string.is_err());
    }

    #[test]
    fn rejects_resume_combined_with_dry_run_before_workdir_or_dry_run_return() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-dry-run-reject").ok()?;
            let plan_path = tmp.write_plan(
                "plan.yaml",
                "tasks:\n- id: T-1\n  title: One\n  status: pending\n- id: T-2\n  title: Two\n  status: pending\n",
            )?;
            let mut opts = base_options(plan_path);
            opts.execution_mode = ExecutionMode::DryRun;
            opts.resume = ResumeMode::Resume;
            opts.worker_mode = CliExecutionMode::WorkspaceWrite;
            opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<2>());
            let spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
            let err = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {});
            assert!(matches!(err, Err(AppError::InvalidConfig { field: "resume", .. })));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_directory_path_when_loading_plan() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("load-dir-read").ok()?;
            let dir_path = PlanPath::try_new(tmp.path.to_str()?.to_owned()).ok()?;
            let err = load_and_compile_plan(&dir_path, PlanFilterMode::Runnable);
            assert!(matches!(err, Err(AppError::Io { operation: "read plan file", .. })));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_oversized_invalid_utf8_empty_and_uncompilable_plans() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("load-errors").ok()?;

            let oversized_path = tmp.path.join("oversized.yaml");
            let oversized_bytes = vec![b'a'; symbiote_plan::MAX_PLAN_YAML_BYTES + 1];
            fs::write(&oversized_path, oversized_bytes).ok()?;
            let oversized = PlanPath::try_new(oversized_path.to_str()?.to_owned()).ok()?;
            assert!(matches!(
                load_and_compile_plan(&oversized, PlanFilterMode::Runnable),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));

            let bad_utf8_path = tmp.path.join("bad_utf8.yaml");
            fs::write(&bad_utf8_path, [0xff_u8, 0xfe_u8]).ok()?;
            let bad_utf8 = PlanPath::try_new(bad_utf8_path.to_str()?.to_owned()).ok()?;
            assert!(matches!(
                load_and_compile_plan(&bad_utf8, PlanFilterMode::Runnable),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));

            let empty_plan = tmp.write_plan("empty.yaml", "")?;
            assert!(matches!(
                load_and_compile_plan(&empty_plan, PlanFilterMode::Runnable),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));

            let done_only = tmp.write_plan(
                "done_only.yaml",
                "tasks:\n- id: T-DONE\n  title: Finished\n  status: completed\n",
            )?;
            assert!(matches!(
                load_and_compile_plan(&done_only, PlanFilterMode::Runnable),
                Err(AppError::PlanCompile(_))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct CappedFakeSpawner {
        inner: ThreadedProcessSpawner<FakeProcessRunner>,
        ceiling: Option<symbiote_adapter_cli::CliTimeoutSecs>,
    }

    impl ProcessSpawner for CappedFakeSpawner {
        type Handle = <ThreadedProcessSpawner<FakeProcessRunner> as ProcessSpawner>::Handle;

        fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
            self.ceiling
        }

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.inner.spawn(spec)
        }

        fn spawn_with_timeout(
            &mut self,
            spec: &CommandSpec,
            timeout: symbiote_adapter_cli::CliTimeoutSecs,
        ) -> Result<Self::Handle, ProcessError> {
            self.inner.spawn_with_timeout(spec, timeout)
        }

        fn spawn_with_budget(
            &mut self,
            spec: &CommandSpec,
            timeout: symbiote_adapter_cli::CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<Self::Handle, ProcessError> {
            self.inner.spawn_with_budget(spec, timeout, budget_ms)
        }

        fn spawn_with_stop_handle(
            &mut self,
            spec: &CommandSpec,
            timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
        ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
            self.inner.spawn_with_stop_handle(spec, timeout, budget_ms)
        }

        fn spawn_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
            timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
        ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
            self.inner.spawn_with_env_policy(spec, env_policy, timeout, budget_ms)
        }
    }

    fn drain_spawned_handle(mut handle: impl SpawnedProcess) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(_)) = handle.try_wait() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        false
    }

    #[test]
    fn validates_pinned_worktree_spawner_limits_and_timeouts() {
        use symbiote_adapter_cli::{
            ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandStdin, ProgramName, WorkingDir,
        };

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("routing-helpers").ok()?;
            let canon_dir = fs::canonicalize(&tmp.path).ok()?;
            let canon_str = canon_dir.to_str()?;

            let five = CliTimeoutSecs::const_new::<5>();
            assert_eq!(
                super::super::routing::shortest_pinned_limit(None, Some(five), None),
                Some((five, 5_000))
            );
            assert_eq!(
                super::super::routing::shortest_pinned_limit(None, None, Some(100)),
                Some((CliTimeoutSecs::DEFAULT, 100))
            );
            assert_eq!(super::super::routing::shortest_pinned_limit(None, None, None), None);

            let prog = ProgramName::try_new("echo".to_owned()).ok()?;
            let spec = CommandSpec {
                program: prog,
                args: CommandArgs::default(),
                stdin: CommandStdin::default(),
                working_dir: WorkingDir::try_new(canon_str.to_owned()).ok(),
            };

            let canon_err =
                super::super::routing::verify_pinned_working_dir_with(&spec, &mut |_| {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
                });
            assert!(matches!(canon_err, Err(ProcessError::SpawnFailed { .. })));

            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("ok-spawn");
            fake.push_stdout("ok-timeout");
            fake.push_stdout("ok-budget");
            fake.push_stdout("ok-stop");
            fake.push_stdout("ok-env");
            let clock = Arc::new(symbiote_runtime::ManualClock::new());
            let mut spawner = super::super::PinnedWorktreeSpawner::new(
                CappedFakeSpawner { inner: ThreadedProcessSpawner::new(fake), ceiling: Some(five) },
                clock.clone(),
            );
            assert_eq!(spawner.max_timeout(), Some(five));
            assert!(spawner.spawn(&spec).is_ok_and(drain_spawned_handle));
            assert!(
                spawner
                    .spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<10>())
                    .is_ok_and(drain_spawned_handle)
            );
            assert!(
                spawner
                    .spawn_with_budget(&spec, CliTimeoutSecs::const_new::<10>(), 2_000)
                    .is_ok_and(drain_spawned_handle)
            );
            assert!(
                spawner
                    .spawn_with_stop_handle(&spec, Some(five), Some(2_000))
                    .is_ok_and(drain_spawned_handle)
            );
            assert!(spawner.spawn_with_stop_handle(&spec, Some(five), Some(0)).is_err());
            let env_policy = ChildEnvPolicy::default();
            assert!(
                spawner
                    .spawn_with_env_policy(&spec, &env_policy, Some(five), Some(2_000))
                    .is_ok_and(drain_spawned_handle)
            );
            assert!(matches!(
                spawner.spawn_with_budget(&spec, five, 0),
                Err(ProcessError::TimedOut { .. })
            ));
            let mut bad_spec = spec;
            bad_spec.working_dir =
                WorkingDir::try_new(tmp.path.join("missing-dir").to_str()?.to_owned()).ok();
            assert!(spawner.spawn_with_stop_handle(&bad_spec, None, None).is_err());
            assert!(spawner.spawn_with_env_policy(&bad_spec, &env_policy, None, None).is_err());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn validates_pinned_worktree_spawner_uncapped_and_expiry_paths() {
        use symbiote_adapter_cli::{
            ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandStdin, ProgramName, WorkingDir,
        };

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("routing-uncapped").ok()?;
            let canon_dir = fs::canonicalize(&tmp.path).ok()?;
            let canon_str = canon_dir.to_str()?;
            let five = CliTimeoutSecs::const_new::<5>();
            let prog = ProgramName::try_new("echo".to_owned()).ok()?;
            let spec = CommandSpec {
                program: prog,
                args: CommandArgs::default(),
                stdin: CommandStdin::default(),
                working_dir: WorkingDir::try_new(canon_str.to_owned()).ok(),
            };
            let env_policy = ChildEnvPolicy::default();
            let mut uncapped_fake = FakeProcessRunner::new();
            uncapped_fake.push_stdout("ok-uncapped-spawn");
            uncapped_fake.push_stdout("ok-uncapped-stop");
            uncapped_fake.push_stdout("ok-uncapped-env");
            let mut uncapped = super::super::PinnedWorktreeSpawner::new(
                CappedFakeSpawner {
                    inner: ThreadedProcessSpawner::new(uncapped_fake),
                    ceiling: None,
                },
                Arc::new(symbiote_runtime::ManualClock::new()),
            );
            assert!(uncapped.spawn(&spec).is_ok_and(drain_spawned_handle));
            assert!(
                uncapped.spawn_with_stop_handle(&spec, None, None).is_ok_and(drain_spawned_handle)
            );
            assert!(
                uncapped
                    .spawn_with_env_policy(&spec, &env_policy, None, None)
                    .is_ok_and(drain_spawned_handle)
            );
            let stepping_clock = Arc::new(SteppingTestClock::new(
                Arc::new(symbiote_runtime::ManualClock::new()),
                5_000,
            ));
            let mut expiring = super::super::PinnedWorktreeSpawner::new(
                CappedFakeSpawner {
                    inner: ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    ceiling: Some(five),
                },
                stepping_clock,
            );
            assert!(matches!(
                expiring.spawn_with_timeout(&spec, five),
                Err(ProcessError::TimedOut { .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct NoopAnchoredHandle;
    impl symbiote_adapter_cli::SpawnedProcess for NoopAnchoredHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }
        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    struct AdvancingMaxTimeoutSpawner {
        clock: Arc<symbiote_runtime::ManualClock>,
        advance_ms: u64,
        ceiling: Option<symbiote_adapter_cli::CliTimeoutSecs>,
        observed_budgets: Vec<Option<u64>>,
    }

    impl ProcessSpawner for AdvancingMaxTimeoutSpawner {
        type Handle = NoopAnchoredHandle;
        fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
            let _ = self.clock.advance_millis(self.advance_ms);
            self.ceiling
        }
        fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.observed_budgets.push(None);
            Ok(NoopAnchoredHandle)
        }
        fn spawn_with_budget(
            &mut self,
            _: &CommandSpec,
            _: symbiote_adapter_cli::CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<Self::Handle, ProcessError> {
            self.observed_budgets.push(Some(budget_ms));
            Ok(NoopAnchoredHandle)
        }
        fn spawn_with_stop_handle(
            &mut self,
            _: &CommandSpec,
            _: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
        ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
            self.observed_budgets.push(budget_ms);
            Ok(NoopAnchoredHandle)
        }
        fn spawn_with_env_policy(
            &mut self,
            _: &CommandSpec,
            _: &symbiote_adapter_cli::ChildEnvPolicy,
            _: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
        ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
            self.observed_budgets.push(budget_ms);
            Ok(NoopAnchoredHandle)
        }
    }

    #[test]
    fn anchors_pinned_worktree_spawner_clock_before_inner_max_timeout() {
        use symbiote_adapter_cli::{
            ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandStdin, ProcessFailure, ProgramName,
            WorkingDir,
        };

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("routing-anchor").ok()?;
            let canon_dir = fs::canonicalize(&tmp.path).ok()?;
            let spec = CommandSpec {
                program: ProgramName::try_new("echo".to_owned()).ok()?,
                args: CommandArgs::default(),
                stdin: CommandStdin::default(),
                working_dir: WorkingDir::try_new(canon_dir.to_str()?.to_owned()).ok(),
            };
            let two = CliTimeoutSecs::const_new::<2>();
            let clock = Arc::new(symbiote_runtime::ManualClock::new());
            let mut spawner = super::super::PinnedWorktreeSpawner::new(
                AdvancingMaxTimeoutSpawner {
                    clock: Arc::clone(&clock),
                    advance_ms: 400,
                    ceiling: Some(two),
                    observed_budgets: Vec::new(),
                },
                Arc::clone(&clock),
            );
            let policy = ChildEnvPolicy::minimal();
            assert!(spawner.spawn(&spec).is_ok());
            assert!(spawner.spawn_with_timeout(&spec, two).is_ok());
            assert!(spawner.spawn_with_budget(&spec, two, 1_000).is_ok());
            assert!(spawner.spawn_with_stop_handle(&spec, Some(two), Some(1_000)).is_ok());
            assert!(spawner.spawn_with_env_policy(&spec, &policy, Some(two), Some(1_000)).is_ok());
            assert_eq!(
                spawner.inner.observed_budgets,
                vec![Some(1_600), Some(1_600), Some(600), Some(600), Some(600)]
            );
            spawner.inner.advance_ms = 1_000;
            spawner.inner.observed_budgets.clear();
            assert!(matches!(
                spawner.spawn_with_budget(&spec, two, 1_000),
                Err(ProcessError::TimedOut { timeout }) if timeout == two
            ));
            assert!(matches!(
                spawner.spawn_with_stop_handle(&spec, Some(two), Some(1_000)),
                Err(ProcessFailure::Terminal(ProcessError::TimedOut { timeout })) if timeout == two
            ));
            assert_eq!(spawner.inner.observed_budgets, Vec::new());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn validates_working_dir_prompt_and_router_bounds() {
        use symbiote_adapter_cli::{
            CapabilityTaskRouter, SyntheticOutcome, TaskRoute, TaskRouteKey, WorkingDir,
        };
        use symbiote_kernel::CapabilityId;
        use symbiote_petri::{GuardTag, TransitionId};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("routing-bounds").ok()?;
            let canon_dir = fs::canonicalize(&tmp.path).ok()?;
            let canon_str = canon_dir.to_str()?;

            assert!(matches!(
                super::super::routing::validated_working_dir("plan_path", ""),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));
            assert!(matches!(
                super::super::routing::validated_working_dir("plan_path", " /tmp "),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));

            let plan_path =
                PlanPath::try_new(tmp.path.join("plan.yaml").to_str()?.to_owned()).ok()?;
            let fallback_err = super::super::routing::fallback_plan_working_dir_with(
                &plan_path,
                ExecutionMode::DryRun,
                &mut |_| Err(io::Error::new(io::ErrorKind::NotFound, "no canon")),
                &mut |_| Err(io::Error::new(io::ErrorKind::NotFound, "no abs")),
            );
            assert!(matches!(
                fallback_err,
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));

            let task_id = symbiote_plan::TaskId::try_new("T-1".to_owned()).ok()?;
            let title = symbiote_plan::TaskTitle::try_new("Run".to_owned()).ok()?;
            let wt = symbiote_plan::TaskWorktreePath::try_new(".".to_owned()).ok()?;
            let bound = symbiote_plan::BoundTask::try_from_plan_task(
                CapabilityId::const_new::<1001>(),
                &symbiote_plan::PlanTask::new(task_id, title, symbiote_plan::TaskStatus::Pending)
                    .with_git_worktree_path(wt),
            )
            .ok()?;
            let fallback_wd = WorkingDir::try_new(canon_str.to_owned()).ok()?;
            let resolve_err = super::super::routing::resolve_task_working_dir_with(
                &bound,
                &fallback_wd,
                ExecutionMode::Execute,
                &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
            );
            assert!(matches!(
                resolve_err,
                Err(AppError::InvalidConfig { field: "git_worktree_path", .. })
            ));

            #[cfg(unix)]
            {
                use std::ffi::OsStr;
                use std::os::unix::ffi::OsStrExt as _;
                let bad_path = Path::new(OsStr::from_bytes(b"/tmp/\xff"));
                assert!(matches!(
                    super::super::routing::path_to_utf8_str(
                        "plan_path",
                        "plan parent directory",
                        bad_path
                    ),
                    Err(AppError::InvalidConfig { field: "plan_path", .. })
                ));
            }

            assert!(matches!(
                super::super::routing::checked_prompt_text(String::new()),
                Err(AppError::InvalidConfig { field: "instructions", .. })
            ));

            let mut router = CapabilityTaskRouter::new();
            let route = TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>()));
            let mut overflowed = false;
            for idx in 1..=2000_u16 {
                let Some(tid) = TransitionId::try_from_u16(idx) else {
                    break;
                };
                let key = TaskRouteKey::root(tid, CapabilityId::const_new::<1>());
                if let Err(AppError::InvalidConfig { field: "task_router", .. }) =
                    super::super::routing::insert_plan_route(&mut router, key, route.clone())
                {
                    overflowed = true;
                    break;
                }
            }
            assert!(overflowed);

            let dummy = super::super::CompiledStepSummary::PlanFork {
                transition_id: TransitionId::const_new::<1>(),
            };
            assert!(
                super::super::CompiledStepList::try_new(vec![dummy; MAX_COMPILED_STEPS + 1])
                    .is_err()
            );

            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn preserves_an_earlier_liveness_timeout_without_a_task_warning() {
        use symbiote_runtime::{ClockPort as _, ManualClock};

        let tmp = TempPlanDir::new("idle-worker").expect("create directory");
        let plan = tmp
            .write_plan("plan.yaml", "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
            .expect("write plan");
        let mut opts = base_options(plan);
        opts.task_timeout = Some("PT3S".parse().expect("three seconds"));
        opts.liveness_timeout_secs =
            Some(symbiote_adapter_cli::LivenessTimeoutSecs::const_new::<1>());
        opts.poll_ms = PollIntervalMs::const_new::<60_000>();
        let clock = ManualClock::new();
        let mut messages = Vec::new();
        let result = execute_plan_with_spawner_and_clock(
            &opts,
            HangingSpawner,
            &clock,
            |duration| {
                let _ = clock.advance(duration);
            },
            |line| {
                let event: Value = serde_json::from_str(line).expect("progress JSON");
                if matches!(event["event"].as_str(), Some("task_soft_limit" | "job_failed")) {
                    messages.push(event);
                }
            },
        );
        assert!(matches!(result, Err(AppError::InvalidConfig { field: "run-plan", .. })));
        assert_eq!(clock.now().as_millis(), 153_000);
        assert_eq!(messages.len(), 3);
        for message in messages {
            assert_eq!(message["failure_class"], "liveness_timed_out");
            assert_eq!(message["diagnostic"], "local CLI subprocess produced no activity for 1s");
        }
    }

    #[test]
    fn warns_once_at_half_a_second_even_when_polls_are_longer_than_the_task_timeout() {
        use symbiote_runtime::{ClockPort as _, ManualClock};

        let tmp = TempPlanDir::new("short-limit").expect("create directory");
        let plan = tmp
            .write_plan("plan.yaml", "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
            .expect("write plan");
        let mut opts = base_options(plan);
        opts.task_timeout = Some("PT1S".parse().expect("one second"));
        // One immediate poll and one full wait suffice without the extra wake at 500 ms.
        opts.max_blocked_polls = MaxBlockedPolls::const_new::<2>();
        opts.poll_ms = PollIntervalMs::const_new::<5_000>();
        let clock = ManualClock::new();
        let mut warnings = Vec::new();
        let mut failures = Vec::new();
        let result = execute_plan_with_spawner_and_clock(
            &opts,
            HangingSpawner,
            &clock,
            |duration| {
                let _ = clock.advance(duration);
            },
            |line| {
                let event: Value = serde_json::from_str(line).expect("progress JSON");
                match event["event"].as_str() {
                    Some("task_soft_limit") => warnings.push((clock.now().as_millis(), event)),
                    Some("job_failed") => failures.push((clock.now().as_millis(), event)),
                    _ => {}
                }
            },
        );
        assert!(matches!(result, Err(AppError::InvalidConfig { field: "run-plan", .. })));
        assert_eq!(warnings.len(), 3);
        assert_eq!(failures.len(), 3);
        for (index, start) in [0, 31_000, 152_000].into_iter().enumerate() {
            assert_eq!(warnings[index].0, start + 500);
            assert_eq!(
                warnings[index].1,
                json!({
                    "format_version": 1, "event": "task_soft_limit", "job_id": index + 1, "task_id": "T-A",
                    "try_number": 1, "soft_limit": "PT0.5S", "hard_limit": "PT1S",
                })
            );
            assert_eq!(failures[index].0, start + 1_000);
            assert_eq!(failures[index].1["failure_class"], "timed_out");
            assert_eq!(
                failures[index].1["diagnostic"],
                "worker stopped at the hard limit (--task-timeout PT1S)"
            );
        }
    }

    #[test]
    fn a_soft_limit_at_the_end_of_a_full_wait_spends_that_poll() {
        use symbiote_runtime::{ClockPort as _, ManualClock};

        let tmp = TempPlanDir::new("full-wait").expect("create directory");
        let plan = tmp
            .write_plan("plan.yaml", "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
            .expect("write plan");
        let mut opts = base_options(plan);
        opts.task_timeout = Some("PT1S".parse().expect("one second"));
        // The immediate poll and the full wait of 500 ms spend the budget.
        opts.max_blocked_polls = MaxBlockedPolls::const_new::<2>();
        opts.poll_ms = PollIntervalMs::const_new::<500>();
        let clock = ManualClock::new();
        let mut events = Vec::new();
        let result = execute_plan_with_spawner_and_clock(
            &opts,
            HangingSpawner,
            &clock,
            |duration| {
                let _ = clock.advance(duration);
            },
            |line| {
                let event: Value = serde_json::from_str(line).expect("progress JSON");
                if matches!(event["event"].as_str(), Some("task_soft_limit" | "job_failed")) {
                    events.push((clock.now().as_millis(), event["event"].clone()));
                }
            },
        );
        assert!(
            matches!(result, Err(AppError::BlockedPollBudgetExceeded { limit, .. }) if limit == opts.max_blocked_polls)
        );
        assert_eq!(events, [(500, json!("task_soft_limit"))]);
    }

    #[cfg(feature = "sim")]
    #[test]
    fn manual_clock_expires_hanging_job_deterministically_without_real_sleep() {
        use symbiote_adapter_cli::{CliTimeoutSecs, StdProcessRunner};
        use symbiote_runtime::{ClockPort as _, ManualClock};
        use symbiote_sim::{SimChildScript, SimProcessControlPort};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("clock-timeout").ok()?;
            let plan_path = tmp.write_plan(
                    "plan.yaml",
                    "tasks:\n  - id: T-TIMEOUT\n    title: Timeout task\n    status: pending\n    depends_on: []\n",
                )?;
            let clock = Arc::new(ManualClock::at_epoch(
                symbiote_runtime::MonotonicInstant::ZERO,
                symbiote_kernel::EpochMillis::from_millis(1_700_000_000_000),
            ));
            let mut control = SimProcessControlPort::new();
            control.push_child(SimChildScript::running());
            let runner = StdProcessRunner::with_clock_control_and_timeout(
                Arc::clone(&clock),
                control,
                CliTimeoutSecs::const_new::<2>(),
            );

            let mut opts = base_options(plan_path);
            opts.max_ticks = MaxTicks::const_new::<64>();
            opts.max_blocked_polls = MaxBlockedPolls::const_new::<32>();
            let sleep_clock = Arc::clone(&clock);
            let mut events = Vec::new();
            let res = execute_plan_with_spawner_and_clock(
                &opts,
                runner,
                Arc::clone(&clock),
                move |dur| {
                    let _ = sleep_clock.advance(dur);
                    let _ = sleep_clock.advance_millis(500);
                },
                |line| events.push(line.to_owned()),
            );
            assert!(matches!(res, Err(AppError::SessionHalted(HaltKind::Idle))));
            assert!(clock.now().as_millis() >= 2_000);
            assert!(events.iter().any(|line| line.contains("\"event\":\"job_failed\"")
                && line.contains("\"reason\":\"timed_out\"")));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "sim")]
    #[test]
    fn manual_clock_enforces_durable_deadline_across_resume_without_real_sleep() {
        use symbiote_adapter_cli::{CliTimeoutSecs, StdProcessRunner};
        use symbiote_runtime::{ClockPort as _, ManualClock};
        use symbiote_sim::{SimChildScript, SimProcessControlPort};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("clock-resume").ok()?;
            let plan_path = tmp.write_plan(
                    "plan.yaml",
                    "tasks:\n  - id: T-A\n    title: Step A\n    status: pending\n    depends_on: []\n  - id: T-B\n    title: Step B\n    status: pending\n    depends_on: [T-A]\n",
                )?;
            let state_dir = tmp.state_dir("durable-deadline")?;

            // Phase 1: submit and complete T-A, then stop right after T-B submits at epoch T0.
            let epoch_t0 = symbiote_kernel::EpochMillis::from_millis(1_700_000_000_000);
            let clock1 =
                Arc::new(ManualClock::at_epoch(symbiote_runtime::MonotonicInstant::ZERO, epoch_t0));
            let mut control1 = SimProcessControlPort::new();
            let ok_a = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["done-a"] }
            })
            .to_string()
            .into_bytes();
            control1.push_child(SimChildScript::completed(ProcessExit::SUCCESS, ok_a, Vec::new()));
            control1.push_child(SimChildScript::running());
            let runner1 = StdProcessRunner::with_clock_control_and_timeout(
                Arc::clone(&clock1),
                control1,
                CliTimeoutSecs::const_new::<10>(),
            );

            let mut fresh_opts = base_options(plan_path.clone());
            fresh_opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());
            fresh_opts.state_dir = Some(state_dir.clone());
            fresh_opts.max_ticks = MaxTicks::const_new::<8>();
            fresh_opts.max_blocked_polls = MaxBlockedPolls::const_new::<2>();
            let res1 = execute_plan_with_spawner_and_clock(
                &fresh_opts,
                runner1,
                Arc::clone(&clock1),
                |_| {},
                |_| {},
            );
            assert!(matches!(res1, Err(AppError::JobsInDoubt(_))));

            let events_raw =
                fs::read_to_string(Path::new(state_dir.as_str()).join("event_log.jsonl")).ok()?;
            let expected_deadline = epoch_t0.as_millis() + 10_000;
            assert!(events_raw.contains(&format!("\"deadline_epoch_ms\":{expected_deadline}")));

            // Phase 2: resume with ManualClock advanced 12s past epoch_t0 (> 10s deadline).
            let clock2 = Arc::new(ManualClock::at_epoch(
                symbiote_runtime::MonotonicInstant::ZERO,
                symbiote_kernel::EpochMillis::from_millis(epoch_t0.as_millis() + 12_000),
            ));
            let mut resume_opts = base_options(plan_path);
            resume_opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());
            resume_opts.state_dir = Some(state_dir);
            resume_opts.resume = ResumeMode::Resume;
            resume_opts.max_ticks = MaxTicks::const_new::<32>();
            let runner2 = StdProcessRunner::with_clock_control_and_timeout(
                Arc::clone(&clock2),
                SimProcessControlPort::new(),
                CliTimeoutSecs::const_new::<10>(),
            );
            assert!(clock2.now_epoch_millis().as_millis() > expected_deadline);
            let res2 = execute_plan_with_spawner_and_clock(
                &resume_opts,
                runner2,
                Arc::clone(&clock2),
                |_| {},
                |_| {},
            );
            assert!(matches!(res2, Err(AppError::JobsInDoubt(_))));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn executes_diamond_plan_with_true_parallelism_and_synthetic_fork() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("diamond").ok()?;
            let plan_path = tmp.write_plan("plan.yaml", DIAMOND_PLAN_YAML)?;
            let mut opts = base_options(plan_path);
            opts.execution_mode = ExecutionMode::DryRun;

            let dry_out = execute_plan_with_spawner(
                &opts,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            )
            .ok()?;
            if let PlanExecutionOutput::DryRun(dry) = dry_out {
                assert_eq!(dry.task_count.into_inner(), 3);
                assert_eq!(dry.transition_count.into_inner(), 4);
                assert_eq!(dry.has_plan_fork, SyntheticStepPresence::Present);
                assert_eq!(dry.has_plan_join, SyntheticStepPresence::Absent);
                assert_eq!(dry.steps.len(), 4);
            } else {
                return None;
            }

            // Execute with a 2-thread barrier proving T-LEFT and T-RIGHT run concurrently.
            opts.execution_mode = ExecutionMode::Execute;
            opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<2>());
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let runner = BarrierParallelRunner {
                barrier: Arc::new(Barrier::new(2)),
                recorded: Arc::clone(&recorded),
            };
            let mut progress_lines = Vec::new();
            let run_out = execute_plan_with_spawner(
                &opts,
                ThreadedProcessSpawner::new(runner),
                std::thread::sleep,
                |line| progress_lines.push(line.to_owned()),
            )
            .ok()?;

            let PlanExecutionOutput::Executed(summary) = run_out else {
                return None;
            };
            assert_eq!(summary.task_count.into_inner(), 3);
            assert_eq!(summary.scope_rollup.len(), 1);
            assert!(summary.scope_rollup[0].output_state.is_returned());
            assert!(summary.scope_rollup[0].drain_state.is_drained());
            assert!(summary.final_context.items().iter().any(|s| s == "left-done"));
            assert!(summary.final_context.items().iter().any(|s| s == "right-done"));
            assert!(summary.final_context.items().iter().any(|s| s == "join-done"));

            // Synthetic PlanFork never spawns a subprocess: only 3 CLI commands ran.
            let specs = recorded.lock().ok()?;
            assert_eq!(specs.len(), 3);
            for spec in specs.iter() {
                let payload =
                    format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
                assert!(!payload.contains("remediation"));
                assert!(!payload.contains("fan-out-implement"));
            }
            drop(specs);
            assert!(progress_lines.iter().all(|l| serde_json::from_str::<Value>(l).is_ok()));
            assert!(progress_lines.iter().any(|l| l.contains("\"event\":\"session_started\"")));
            assert!(progress_lines.iter().any(|l| l.contains("\"event\":\"job_created\"")));
            assert!(progress_lines.iter().any(|l| l.contains("\"event\":\"completed\"")));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persists_state_dir_and_resumes_after_tick_budget_interruption() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume").ok()?;
            let seq_yaml = "\
tasks:
- id: T-ONE
  title: First sequential task
  status: pending
- id: T-TWO
  title: Second sequential task
  status: pending
  depends_on:
  - T-ONE
";
            let plan_path = tmp.write_plan("seq.yaml", seq_yaml)?;
            let state_dir = tmp.state_dir("state")?;

            // First run stops after T-ONE finishes (5 ticks: CreateJob, SubmitJob, MarkRunning,
            // JobSucceeded, then CreateJob for T-TWO) using max_ticks = 5.
            let mut first_opts = base_options(plan_path.clone());
            first_opts.state_dir = Some(state_dir.clone());
            first_opts.max_ticks = MaxTicks::const_new::<5>();
            let mut runner1 = FakeProcessRunner::new();
            runner1.push_stdout(agy_ok("one-complete"));
            let first_res = execute_plan_with_spawner(
                &first_opts,
                ThreadedProcessSpawner::new(runner1),
                std::thread::sleep,
                |_| {},
            );
            assert_eq!(
                first_res,
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<5>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );
            assert_eq!(first_res.err().map(|e| e.exit_code()), Some(EXIT_CODE_RESUMABLE_STOP));

            // Starting fresh again on the non-empty state_dir fails closed.
            assert!(matches!(
                execute_plan_with_spawner(
                    &first_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            // Resume completes T-TWO without re-running T-ONE (only 1 scripted output!).
            let mut resume_opts = base_options(plan_path);
            resume_opts.state_dir = Some(state_dir);
            resume_opts.resume = ResumeMode::Resume;
            resume_opts.max_ticks = MaxTicks::const_new::<32>();
            let mut runner2 = FakeProcessRunner::new();
            runner2.push_stdout(agy_ok("two-complete"));
            let mut resume_events = Vec::new();
            let second_res = execute_plan_with_spawner(
                &resume_opts,
                ThreadedProcessSpawner::new(runner2),
                std::thread::sleep,
                |line| resume_events.push(line.to_owned()),
            )
            .ok()?;
            let PlanExecutionOutput::Executed(summary) = second_res else {
                return None;
            };
            assert_eq!(summary.resume, ResumeMode::Resume);
            assert!(summary.final_context.items().iter().any(|s| s == "one-complete"));
            assert!(summary.final_context.items().iter().any(|s| s == "two-complete"));
            assert!(resume_events.iter().any(|l| l.contains("\"event\":\"session_recovered\"")));

            // Resuming an already-completed state_dir succeeds with 0 progress ticks!
            let already_done = execute_plan_with_spawner(
                &resume_opts,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            )
            .ok()?;
            let PlanExecutionOutput::Executed(done_summary) = already_done else {
                return None;
            };
            assert_eq!(done_summary.ticks.into_inner(), 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn resume_fails_closed_when_plan_bindings_or_workflow_drifted() {
        const ORIG: &str = "tasks:\n- id: T-ONE\n  title: First\n  description: Desc 1\n  status: pending\n- id: T-TWO\n  title: Second\n  description: Desc 2\n  status: pending\n  depends_on:\n  - T-ONE\n";
        const REPLACED: &str = "tasks:\n- id: T-ONE\n  title: First\n  description: Desc 1\n  status: pending\n- id: T-REPLACED\n  title: Replaced\n  description: Different\n  status: pending\n  depends_on:\n  - T-ONE\n";
        const EXPANDED: &str = "tasks:\n- id: T-ONE\n  title: First\n  description: Desc 1\n  status: pending\n- id: T-TWO\n  title: Second\n  description: Desc 2\n  status: pending\n  depends_on:\n  - T-ONE\n- id: T-THREE\n  title: Third\n  status: pending\n  depends_on:\n  - T-TWO\n";

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-drift").ok()?;
            let plan_path = tmp.write_plan("seq.yaml", ORIG)?;
            let state_dir = tmp.state_dir("state")?;
            let mut first_opts = base_options(plan_path);
            first_opts.state_dir = Some(state_dir.clone());
            first_opts.max_ticks = MaxTicks::const_new::<5>();
            let mut runner1 = FakeProcessRunner::new();
            runner1.push_stdout(agy_ok("one-complete"));
            assert_eq!(
                execute_plan_with_spawner(
                    &first_opts,
                    ThreadedProcessSpawner::new(runner1),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<5>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );

            // 1. Replacing T-TWO at the same positional CapabilityId fails closed on bindings.
            let mut resume_opts = base_options(tmp.write_plan("seq.yaml", REPLACED)?);
            resume_opts.state_dir = Some(state_dir.clone());
            resume_opts.resume = ResumeMode::Resume;
            resume_opts.max_ticks = MaxTicks::const_new::<32>();
            let replaced_res =
                execute_plan_with_spawner(&resume_opts, HangingSpawner, |_| {}, |_| {});
            assert!(matches!(
                &replaced_res,
                Err(AppError::InvalidConfig { field: "plan_path", detail })
                    if detail.contains("plan_bindings.json")
            ));

            // 2. Adding T-THREE changes WorkflowNet topology and fails closed on workflow check.
            resume_opts.plan_path = tmp.write_plan("seq.yaml", EXPANDED)?;
            let topo_res = execute_plan_with_spawner(&resume_opts, HangingSpawner, |_| {}, |_| {});
            assert!(matches!(
                &topo_res,
                Err(AppError::InvalidConfig { field: "plan_path", detail })
                    if detail.contains("SessionStarted workflow")
            ));

            // 3. Unknown field or missing plan_bindings.json fails closed.
            resume_opts.plan_path = tmp.write_plan("seq.yaml", ORIG)?;
            let bindings_file = PathBuf::from(state_dir.as_str()).join("plan_bindings.json");
            let backup = fs::read(&bindings_file).ok()?;
            fs::write(&bindings_file, br#"{"filter":"runnable","bindings":[],"unexpected":true}"#)
                .ok()?;
            assert!(matches!(
                execute_plan_with_spawner(&resume_opts, HangingSpawner, |_| {}, |_| {}),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            fs::remove_file(&bindings_file).ok()?;
            assert!(matches!(
                execute_plan_with_spawner(&resume_opts, HangingSpawner, |_| {}, |_| {}),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            // 4. Restoring original plan_bindings.json lets --resume complete cleanly.
            fs::write(&bindings_file, backup).ok()?;
            let mut runner2 = FakeProcessRunner::new();
            runner2.push_stdout(agy_ok("two-complete"));
            assert!(
                execute_plan_with_spawner(
                    &resume_opts,
                    ThreadedProcessSpawner::new(runner2),
                    std::thread::sleep,
                    |_| {},
                )
                .is_ok()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_missing_worktree_blocked_budget_and_invalid_resume() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("errors").ok()?;
            let wt_dir = tmp.path.join("existing-wt");
            fs::create_dir_all(&wt_dir).ok()?;
            let good_yaml = format!(
                "tasks:\n- id: T-WT\n  title: Worktree task\n  status: pending\n  git_worktree_path: {}\n",
                wt_dir.display()
            );
            let good_path = tmp.write_plan("good.yaml", &good_yaml)?;
            let compiled = load_and_compile_plan(&good_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps) =
                build_plan_router(&good_path, &compiled, ExecutionMode::Execute).ok()?;
            let canon_wt_dir = fs::canonicalize(&wt_dir).ok()?;
            assert_eq!(
                steps[0].working_dir().map(symbiote_adapter_cli::WorkingDir::as_str),
                canon_wt_dir.to_str()
            );

            let missing_wt = tmp.path.join("does-not-exist-wt");
            let bad_wt_yaml = format!(
                "tasks:\n- id: T-BAD\n  title: Missing worktree\n  status: pending\n  git_worktree_path: {}\n",
                missing_wt.display()
            );
            let bad_path = tmp.write_plan("bad-wt.yaml", &bad_wt_yaml)?;
            // DryRun allows non-existing worktree path syntax validation, while Execute fails closed.
            let bad_compiled = load_and_compile_plan(&bad_path, PlanFilterMode::Runnable).ok()?;
            assert!(build_plan_router(&bad_path, &bad_compiled, ExecutionMode::DryRun).is_ok());
            assert!(matches!(
                build_plan_router(&bad_path, &bad_compiled, ExecutionMode::Execute),
                Err(AppError::InvalidConfig { field: "git_worktree_path", .. })
            ));

            // Hanging worker hits BlockedPollBudgetExceeded without consuming max_ticks.
            let mut hang_opts = base_options(good_path.clone());
            hang_opts.max_blocked_polls = MaxBlockedPolls::const_new::<3>();
            let mut sleep_calls = 0usize;
            let hang_res =
                execute_plan_with_spawner(&hang_opts, HangingSpawner, |_| sleep_calls += 1, |_| {});
            assert_eq!(
                hang_res,
                Err(AppError::BlockedPollBudgetExceeded {
                    limit: MaxBlockedPolls::const_new::<3>(),
                    resumability: BudgetStopResumability::Transient,
                })
            );
            assert_eq!(hang_res.err().map(|e| e.exit_code()), Some(EXIT_CODE_FAILURE));
            assert_eq!(sleep_calls, 2);

            // Resume without state_dir, missing state_dir, or empty state_dir fails closed.
            let mut no_dir = base_options(good_path.clone());
            no_dir.resume = ResumeMode::Resume;
            assert!(matches!(
                execute_plan_with_spawner(&no_dir, HangingSpawner, |_| {}, |_| {}),
                Err(AppError::MissingConfig(_))
            ));

            let mut missing_dir = base_options(good_path.clone());
            missing_dir.resume = ResumeMode::Resume;
            missing_dir.state_dir = tmp.state_dir("nonexistent-state");
            assert!(matches!(
                execute_plan_with_spawner(&missing_dir, HangingSpawner, |_| {}, |_| {}),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            let empty_state = tmp.path.join("empty-state");
            fs::create_dir_all(&empty_state).ok()?;
            let mut empty_dir_opts = base_options(good_path);
            empty_dir_opts.resume = ResumeMode::Resume;
            empty_dir_opts.state_dir = StateDirPath::try_new(empty_state.to_str()?.to_owned()).ok();
            assert!(matches!(
                execute_plan_with_spawner(&empty_dir_opts, HangingSpawner, |_| {}, |_| {}),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            // Missing plan file fails closed with AppError::Io.
            let missing_plan =
                PlanPath::from_str(tmp.path.join("no-such-plan.yaml").to_str()?).ok()?;
            assert!(matches!(
                load_and_compile_plan(&missing_plan, PlanFilterMode::Runnable),
                Err(AppError::Io { operation: "open plan file", .. })
            ));

            // Failed worker halts cleanly with HaltKind::Idle.
            let mut fail_opts = base_options(tmp.write_plan(
                "fail.yaml",
                "tasks:\n- id: T-F\n  title: Fail task\n  status: pending\n",
            )?);
            let mut fail_runner = FakeProcessRunner::new();
            fail_runner.push_error(ProcessError::NoScriptedResponse);
            let mut halt_lines = Vec::new();
            let fail_res = execute_plan_with_spawner(
                &fail_opts,
                ThreadedProcessSpawner::new(fail_runner),
                std::thread::sleep,
                |line| halt_lines.push(line.to_owned()),
            );
            assert_eq!(fail_res, Err(AppError::SessionHalted(HaltKind::Idle)));
            assert!(halt_lines.iter().any(|l| l.contains("\"event\":\"halted\"")));
            fail_opts.provider = CliProviderChoice::Codex;
            assert_eq!(fail_opts.provider, CliProviderChoice::Codex);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn reports_terminal_idle_and_stuck_consistently_on_exact_last_tick() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("exact-last-tick").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-SINGLE\n  title: Single task\n  status: pending\n",
            )?;

            // A single-task failure takes 4 progress ticks (Create, Submit, Running, Failed).
            // Both max_ticks = 4 (exact last tick) and max_ticks = 5 must report HaltKind::Idle.
            for limit in [MaxTicks::const_new::<4>(), MaxTicks::const_new::<5>()] {
                let mut opts = base_options(plan_path.clone());
                opts.max_ticks = limit;
                let mut runner = FakeProcessRunner::new();
                runner.push_error(ProcessError::NoScriptedResponse);
                let mut events = Vec::new();
                let res = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(runner),
                    std::thread::sleep,
                    |line| events.push(line.to_owned()),
                );
                assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Idle)));
                assert!(
                    events.iter().any(|l| l.contains("\"halt_kind\":\"idle\"")),
                    "expected idle halt event for limit={limit:?}, got {events:?}"
                );
            }

            // Inline splice whose entry requires GuardTag(2) while outcome is GuardTag(1)
            // leaves an unmatched guarded token (Stuck) after 5 progress ticks
            // (Create, Submit, Running, Succeeded, SpliceAdmitted).
            let guarded_inline = json!({
                "status": "SUCCESS",
                "structured_output": {
                    "outcome": 1,
                    "context_delta": ["spliced"],
                    "expansion": {
                        "InlineWorkflow": {
                            "net": {
                                "places": [10, 11],
                                "transitions": [{
                                    "id": 10,
                                    "inputs": [{ "place": 10, "kind": "dependency", "guard": 2 }],
                                    "outputs": [11],
                                    "body": { "Atomic": 99 }
                                }]
                            },
                            "entry": 10,
                            "exit": 11,
                            "terminals": []
                        }
                    }
                }
            })
            .to_string();
            for limit in [MaxTicks::const_new::<5>(), MaxTicks::const_new::<6>()] {
                let mut opts = base_options(plan_path.clone());
                opts.max_ticks = limit;
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(guarded_inline.clone());
                let mut events = Vec::new();
                let res = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(runner),
                    std::thread::sleep,
                    |line| events.push(line.to_owned()),
                );
                assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Stuck)));
                assert!(
                    events.iter().any(|l| l.contains("\"halt_kind\":\"stuck\"")),
                    "expected stuck halt event for limit={limit:?}, got {events:?}"
                );
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn finalizes_summary_when_total_blocked_polls_exceeds_one_million() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("wide-blocked-polls").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-WAIT\n  title: Waited task\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (router, _) =
                build_plan_router(&plan_path, &compiled, ExecutionMode::Execute).ok()?;
            let opts = base_options(plan_path);
            let cfg = crate::session::build_cli_provider_config(
                opts.provider.to_cli_provider_kind(),
                None,
                symbiote_adapter_cli::CliExecutionMode::ReadOnly,
                &crate::cli::CliEnvPassthrough::empty(),
            );
            let worker = symbiote_adapter_cli::ConcurrentCliWorkerPort::with_clock(
                cfg,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                symbiote_runtime::ManualClock::new(),
                Vec::new(),
            )
            .with_task_router(router);
            let mut coord = symbiote_runtime::Coordinator::with_context_sink(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                worker,
                symbiote_runtime::DeterministicEnv::new(),
                symbiote_scheduler::SchedulerPolicy::new(
                    opts.capacity.resolve_fresh(),
                    symbiote_scheduler::CausalFifoRanker,
                ),
                symbiote_context::ContextStore::new(),
                symbiote_runtime::NoopContextSink,
            );
            drop(
                coord
                    .start_session(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        compiled.workflow().clone(),
                        symbiote_context::Context::empty(),
                        symbiote_petri::GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            let params = PlanLoopParams {
                options: &opts,
                compiled: &compiled,
                steps: &[],
                effective_capacity: opts.capacity.resolve_fresh(),
                max_ticks: opts.max_ticks,
                poll_ms: opts.poll_ms,
                max_blocked_polls: opts.max_blocked_polls,
            };
            let mut events = Vec::new();
            let mut warnings = Vec::new();
            let summary = finalize_plan_summary_dyn(
                &params,
                symbiote_kernel::SessionId::const_new::<1>(),
                &coord,
                8,
                BlockedPollCount::const_new::<1_000_002>(),
                &[],
                &mut |line| {
                    events.push(line.to_owned());
                },
                &mut warnings,
            )
            .ok()?;
            assert_eq!(summary.blocked_polls.into_inner(), 1_000_002);
            assert!(events.iter().any(|l| l.contains("\"blocked_polls\":1000002")));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn sample_composite_facts(
        e1: symbiote_event_log::EventId,
        ctx1: symbiote_context::ContextId,
        g1: symbiote_petri::GuardTag,
        tok: symbiote_kernel::KernelToken,
    ) -> Vec<symbiote_kernel::Fact> {
        use symbiote_kernel::Fact;

        let t1 = symbiote_petri::TransitionId::const_new::<1>();
        let root = symbiote_kernel::ROOT_SCOPE_ID;
        let rev1 = symbiote_kernel::INITIAL_REVISION_ID;
        let child = symbiote_kernel::ScopeInstanceId::const_new::<2>();
        vec![
            Fact::CompositeEntered {
                parent_scope: root,
                child_scope: child,
                parent_revision: rev1,
                transition: t1,
                consumed_tokens: vec![tok],
                entry_context_id: ctx1,
                entry_outcome: g1,
                causes: vec![e1],
            },
            Fact::CompositeEntryRejected {
                parent_scope: root,
                parent_revision: rev1,
                transition: t1,
                consumed_tokens: vec![tok],
                reason: symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
                causes: vec![e1],
            },
            Fact::CompositeExited {
                parent_scope: root,
                child_scope: child,
                exit_token: tok,
                causes: vec![e1],
            },
        ]
    }

    fn sample_all_facts(
        wf: &symbiote_petri::WorkflowNet<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>,
        e1: symbiote_event_log::EventId,
        e2: symbiote_event_log::EventId,
    ) -> Vec<symbiote_kernel::Fact> {
        use symbiote_kernel::Fact;

        let ctx1 = symbiote_context::ContextId::const_new::<1>();
        let g1 = symbiote_petri::GuardTag::const_new::<1>();
        let tok = symbiote_kernel::KernelToken::new(e1, ctx1, g1);
        let t1 = symbiote_petri::TransitionId::const_new::<1>();
        let j1 = symbiote_kernel::JobId::const_new::<1>();
        let j2 = symbiote_kernel::JobId::const_new::<2>();
        let root = symbiote_kernel::ROOT_SCOPE_ID;
        let rev1 = symbiote_kernel::INITIAL_REVISION_ID;
        let mut facts = vec![
            Fact::SessionStarted {
                session: symbiote_kernel::SessionId::const_new::<1>(),
                workflow: wf.clone(),
                initial_context_id: ctx1,
                entry_outcome: g1,
                run_salt: None,
                causes: vec![],
            },
            Fact::JobCreated {
                scope: root,
                revision: rev1,
                job: j1,
                transition: t1,
                input_tokens: vec![(symbiote_petri::PortKind::Dependency, tok)],
                causes: vec![e1],
            },
            Fact::JobSubmitted {
                job: j1,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumed_guidance_count: None,
                causes: vec![e1],
            },
            Fact::JobRunning { job: j1, causes: vec![e1] },
            Fact::JobInDoubt { job: j1, causes: vec![e1] },
            Fact::JobSucceeded {
                job: j1,
                outcome: g1,
                output_context_id: ctx1,
                proposed_expansion: None,
                causes: vec![e1],
            },
            Fact::JobFailed {
                job: j1,
                reason: symbiote_kernel::FailureKind::TimedOut,
                causes: vec![e1],
            },
            Fact::JobCancelled { job: j1, causes: vec![e1] },
            Fact::JobRetried {
                superseded: j1,
                replacement: j2,
                evidence_event: e2,
                causes: vec![e1],
            },
            Fact::CancelRequested { job: j1, causes: vec![e1] },
            Fact::CancelAcknowledged { job: j1, causes: vec![e1] },
            Fact::RetryEvidenceRecorded {
                job: j1,
                evidence: symbiote_kernel::RetrySafetyEvidence::typed_semantics(
                    symbiote_kernel::RetryWitnessId::const_new::<1>(),
                ),
                causes: vec![e1],
            },
            Fact::LateNotificationRecorded { job: j1, detail: "late".to_owned(), causes: vec![e1] },
            Fact::SpliceAdmitted {
                scope: root,
                source_result_event: e2,
                new_revision: symbiote_kernel::RevisionId::const_new::<2>(),
                causes: vec![e1],
            },
            Fact::SpliceRejected {
                scope: root,
                source_result_event: e2,
                reason: symbiote_kernel::SpliceRejectionReason::PlaceLimitExceeded,
                causes: vec![e1],
            },
            Fact::AdmissionsPaused { session: None, causes: vec![e1] },
            Fact::AdmissionsResumed { session: None, causes: vec![e2] },
            Fact::SessionCompleted {
                session: symbiote_kernel::SessionId::const_new::<1>(),
                head_context_id: ctx1,
                causes: vec![e2],
            },
            Fact::SessionCancelled {
                session: symbiote_kernel::SessionId::const_new::<2>(),
                causes: vec![e2],
            },
            Fact::ContextUpdated {
                session: symbiote_kernel::SessionId::const_new::<1>(),
                previous_head: ctx1,
                context_id: symbiote_context::ContextId::const_new::<2>(),
                causes: vec![e1],
            },
        ];
        if let Ok(guidance) = symbiote_runtime::SteeringGuidance::try_new("focus".to_owned()) {
            facts.push(Fact::SteeringGuidanceQueued { session: None, guidance, causes: vec![e1] });
        }
        facts.extend(sample_composite_facts(e1, ctx1, g1, tok));
        facts
    }

    #[test]
    fn formats_all_fact_variants_as_valid_ndjson() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("ndjson").ok()?;
            let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let e1 = symbiote_event_log::EventId::try_new(1, 1).ok()?;
            let e2 = symbiote_event_log::EventId::try_new(1, 2).ok()?;
            let mut log = symbiote_event_log::EventLog::new();
            for (idx, fact) in sample_all_facts(compiled.workflow(), e1, e2).into_iter().enumerate()
            {
                let seq = u64::try_from(idx + 1).ok()?;
                let id = symbiote_event_log::EventId::try_new(1, seq).ok()?;
                let accepted = log.restore_accepted(id, fact).ok()?;
                let line = format_fact_progress_ndjson(&accepted, &compiled);
                assert!(!line.contains('\n'));
                let parsed = serde_json::from_str::<Value>(&line).ok()?;
                assert!(parsed["event"].is_string());
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn forwards_worker_mode_to_agy_codex_and_enforces_resume_consistency() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("worker-mode").ok()?;
            let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;

            // Dry-run reflects configured worker_mode.
            let mut dry_opts = base_options(plan_path.clone());
            dry_opts.execution_mode = ExecutionMode::DryRun;
            dry_opts.worker_mode = CliExecutionMode::WorkspaceWrite;
            let dry_out = execute_plan_with_spawner(
                &dry_opts,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            )
            .ok()?;
            assert!(matches!(
                dry_out,
                PlanExecutionOutput::DryRun(dry)
                    if dry.worker_mode == CliExecutionMode::WorkspaceWrite
            ));

            // Workspace-write execution forwards `--mode auto` for agy and persists worker_mode.
            let state_dir = tmp.state_dir("state-agy")?;
            let mut agy_fake = FakeProcessRunner::new();
            agy_fake.push_stdout(agy_ok("a-done"));
            let agy_shared = symbiote_adapter_cli::SharedProcessRunner::new(agy_fake);
            let mut part1 = base_options(plan_path.clone());
            part1.state_dir = Some(state_dir.clone());
            part1.worker_mode = CliExecutionMode::WorkspaceWrite;
            part1.max_ticks = MaxTicks::const_new::<4>();
            let interrupted = execute_plan_with_spawner(
                &part1,
                ThreadedProcessSpawner::new(agy_shared.clone()),
                std::thread::sleep,
                |_| {},
            );
            assert_eq!(
                interrupted,
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<4>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );
            let agy_recorded = agy_shared.inspect(|r| r.recorded().to_vec()).ok()?;
            assert_eq!(agy_recorded.len(), 1);
            assert_eq!(
                &agy_recorded[0].args.as_slice()[..5],
                &["--sandbox", "--output-format", "json", "--mode", "auto"]
            );

            let persisted_raw =
                fs::read_to_string(tmp.path.join("state-agy/plan_bindings.json")).ok()?;
            let persisted_json = serde_json::from_str::<Value>(&persisted_raw).ok()?;
            assert_eq!(persisted_json["worker_mode"], "workspace-write");

            // Resuming with mismatched worker_mode fails closed with field == "worker_mode".
            let mut mismatched_resume = part1.clone();
            mismatched_resume.resume = ResumeMode::Resume;
            mismatched_resume.worker_mode = CliExecutionMode::ReadOnly;
            mismatched_resume.max_ticks = MaxTicks::const_new::<32>();
            assert!(matches!(
                execute_plan_with_spawner(
                    &mismatched_resume,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "worker_mode", .. })
            ));

            // Resuming with matching workspace-write completes T-B.
            let mut resume_fake = FakeProcessRunner::new();
            resume_fake.push_stdout(agy_ok("b-done"));
            let resume_shared = symbiote_adapter_cli::SharedProcessRunner::new(resume_fake);
            let mut matched_resume = part1;
            matched_resume.resume = ResumeMode::Resume;
            matched_resume.max_ticks = MaxTicks::const_new::<32>();
            let resumed = execute_plan_with_spawner(
                &matched_resume,
                ThreadedProcessSpawner::new(resume_shared.clone()),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(
                resumed,
                PlanExecutionOutput::Executed(summary)
                    if summary.worker_mode == CliExecutionMode::WorkspaceWrite
            ));
            let resume_recorded = resume_shared.inspect(|r| r.recorded().to_vec()).ok()?;
            assert_eq!(resume_recorded.len(), 1);
            assert_eq!(
                &resume_recorded[0].args.as_slice()[..5],
                &["--sandbox", "--output-format", "json", "--mode", "auto"]
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn forwards_worker_mode_workspace_write_to_codex() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("worker-mode-codex").ok()?;
            let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
            let mut codex_fake = FakeProcessRunner::new();
            for delta in ["ca", "cb"] {
                codex_fake.push_stdout(
                    json!({
                        "type": "item.completed",
                        "item": {
                            "type": "agent_message",
                            "text": json!({ "outcome": 1, "context_delta": [delta] }).to_string()
                        }
                    })
                    .to_string(),
                );
            }
            let codex_shared = symbiote_adapter_cli::SharedProcessRunner::new(codex_fake);
            let mut codex_opts = base_options(plan_path);
            codex_opts.provider = CliProviderChoice::Codex;
            codex_opts.worker_mode = CliExecutionMode::WorkspaceWrite;
            let codex_out = execute_plan_with_spawner(
                &codex_opts,
                ThreadedProcessSpawner::new(codex_shared.clone()),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(
                codex_out,
                PlanExecutionOutput::Executed(summary)
                    if summary.worker_mode == CliExecutionMode::WorkspaceWrite
            ));
            let codex_recorded = codex_shared.inspect(|r| r.recorded().to_vec()).ok()?;
            assert_eq!(codex_recorded.len(), 2);
            for spec in codex_recorded {
                assert_eq!(
                    &spec.args.as_slice()[..7],
                    &[
                        "exec",
                        "--json",
                        "--ephemeral",
                        "--sandbox",
                        "workspace-write",
                        "--color",
                        "never",
                    ]
                );
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn pre_dispatch_context_overflow_emits_neutral_validation_fallback_diagnostic() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("ctx-overflow-diag").ok()?;
            let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
            let mut opts = base_options(plan_path);
            opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());

            let big_a: Vec<String> = (0..140).map(|i| format!("a-{i}")).collect();
            let big_b: Vec<String> = (0..140).map(|i| format!("b-{i}")).collect();
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": big_a }
                })
                .to_string(),
            );
            runner.push_stdout(
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": big_b }
                })
                .to_string(),
            );

            let mut events = Vec::new();
            let res = execute_plan_with_spawner(
                &opts,
                ThreadedProcessSpawner::new(runner),
                std::thread::sleep,
                |line| {
                    if let Ok(val) = serde_json::from_str::<Value>(line) {
                        events.push(val);
                    }
                },
            );
            assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Idle)));
            let failed = events.iter().find(|ev| ev["event"] == "job_failed")?;
            assert_eq!(failed["reason"], "validation_rejected");
            assert_eq!(failed["failure_class"], "validation_rejected");
            assert_eq!(failed["diagnostic"], "job rejected by validation rules");
            assert_eq!(failed["exit_code"], Value::Null);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn legacy_plan_bindings_without_worker_mode_defaults_to_read_only() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("legacy-bindings").ok()?;
            let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
            let state_dir = tmp.state_dir("state")?;
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout(agy_ok("a-done"));
            let mut part1 = base_options(plan_path);
            part1.state_dir = Some(state_dir);
            part1.max_ticks = MaxTicks::const_new::<4>();
            assert_eq!(
                execute_plan_with_spawner(
                    &part1,
                    ThreadedProcessSpawner::new(fake),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<4>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );

            // Strip `worker_mode` from plan_bindings.json to simulate pre-worker-mode state.
            let bindings_path = tmp.path.join("state/plan_bindings.json");
            let mut raw_val =
                serde_json::from_str::<Value>(&fs::read_to_string(&bindings_path).ok()?).ok()?;
            if let Some(obj) = raw_val.as_object_mut() {
                drop(obj.remove("worker_mode"));
            }
            fs::write(&bindings_path, serde_json::to_vec(&raw_val).ok()?).ok()?;

            // Resuming with workspace-write fails closed against legacy read-only state.
            let mut bad_resume = part1.clone();
            bad_resume.resume = ResumeMode::Resume;
            bad_resume.worker_mode = CliExecutionMode::WorkspaceWrite;
            bad_resume.max_ticks = MaxTicks::const_new::<32>();
            assert!(matches!(
                execute_plan_with_spawner(
                    &bad_resume,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "worker_mode", .. })
            ));

            // Resuming with read-only succeeds cleanly.
            let mut resume_fake = FakeProcessRunner::new();
            resume_fake.push_stdout(agy_ok("b-done"));
            let mut ok_resume = part1;
            ok_resume.resume = ResumeMode::Resume;
            ok_resume.max_ticks = MaxTicks::const_new::<32>();
            assert!(
                execute_plan_with_spawner(
                    &ok_resume,
                    ThreadedProcessSpawner::new(resume_fake),
                    std::thread::sleep,
                    |_| {},
                )
                .is_ok()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persisted_plan_bindings_rejects_null_and_unknown_catalog_while_defaulting_omission() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("catalog-bindings-validation").ok()?;
            let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
            let state_dir = tmp.state_dir("state")?;
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout(agy_ok("a-done"));
            let mut part1 = base_options(plan_path);
            part1.catalog = CatalogMode::Starter;
            part1.state_dir = Some(state_dir);
            part1.max_ticks = MaxTicks::const_new::<4>();
            assert_eq!(
                execute_plan_with_spawner(
                    &part1,
                    ThreadedProcessSpawner::new(fake),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<4>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );

            let bindings_path = tmp.path.join("state/plan_bindings.json");
            let original_bytes = fs::read(&bindings_path).ok()?;
            let original_val = serde_json::from_slice::<Value>(&original_bytes).ok()?;

            let mut resume_none = part1.clone();
            resume_none.catalog = CatalogMode::None;
            resume_none.resume = ResumeMode::Resume;
            resume_none.max_ticks = MaxTicks::const_new::<32>();

            // 1. Mismatching persisted "starter" vs resumed "none" fails with field="catalog".
            assert!(matches!(
                execute_plan_with_spawner(
                    &resume_none,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "catalog", .. })
            ));

            // 2. Explicit JSON null and unknown catalog strings fail closed as corrupt.
            for bad_val in [Value::Null, Value::String("rogue".to_owned())] {
                let mut mutated = original_val.clone();
                if let Some(obj) = mutated.as_object_mut() {
                    drop(obj.insert("catalog".to_owned(), bad_val));
                }
                fs::write(&bindings_path, serde_json::to_vec(&mutated).ok()?).ok()?;
                assert!(matches!(
                    execute_plan_with_spawner(
                        &resume_none,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                        if detail.contains("plan_bindings.json")
                ));
            }

            // 3. Omitted catalog key (legacy file) defaults to CatalogMode::None:
            //    rejects --catalog starter, accepts --catalog none.
            let mut legacy_val = original_val;
            if let Some(obj) = legacy_val.as_object_mut() {
                drop(obj.remove("catalog"));
            }
            fs::write(&bindings_path, serde_json::to_vec(&legacy_val).ok()?).ok()?;
            let mut resume_starter = part1;
            resume_starter.resume = ResumeMode::Resume;
            resume_starter.max_ticks = MaxTicks::const_new::<32>();
            assert!(matches!(
                execute_plan_with_spawner(
                    &resume_starter,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "catalog", .. })
            ));

            // 4. Omitted catalog key resumes cleanly to completion with --catalog none
            //    without restoring starter bindings.
            let mut resume_fake = FakeProcessRunner::new();
            resume_fake.push_stdout(agy_ok("b-done"));
            assert!(matches!(
                execute_plan_with_spawner(
                    &resume_none,
                    ThreadedProcessSpawner::new(resume_fake),
                    std::thread::sleep,
                    |_| {},
                ),
                Ok(PlanExecutionOutput::Executed(_))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn programmatic_dry_run_rejects_starter_catalog_with_workspace_write() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("dry-run-catalog-conflict").ok()?;
            let plan_path =
                tmp.write_plan("one.yaml", "tasks:\n- id: T-A\n  title: One\n  status: pending\n")?;
            let mut opts = base_options(plan_path);
            opts.execution_mode = ExecutionMode::DryRun;
            for (catalog, worker_mode, expect_conflict) in [
                (CatalogMode::None, CliExecutionMode::ReadOnly, false),
                (CatalogMode::None, CliExecutionMode::WorkspaceWrite, false),
                (CatalogMode::Starter, CliExecutionMode::ReadOnly, false),
                (CatalogMode::Starter, CliExecutionMode::WorkspaceWrite, true),
            ] {
                opts.catalog = catalog;
                opts.worker_mode = worker_mode;
                let res = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                );
                if expect_conflict {
                    assert!(matches!(res, Err(AppError::InvalidConfig { field: "catalog", .. })));
                } else {
                    assert!(matches!(res, Ok(PlanExecutionOutput::DryRun(_))));
                }
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn temp_plan_dir_preserves_preexisting_marker_on_collision_and_early_error() {
        let checked = (|| -> Option<()> {
            let sandbox = TempPlanDir::new("collision-sandbox").ok()?;
            let pid = std::process::id();
            let colliding = sandbox.path.join(format!("symbiote-app-plan-audit-{pid}-0"));
            let marker = colliding.join("owner");
            fs::create_dir(&colliding).ok()?;
            fs::write(&marker, b"previous owner").ok()?;

            // 1. Early-error startup (exhausted retry budget): Drop is never armed.
            assert!(TempPlanDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 1).is_err());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            // 2. Normal completion: skips colliding candidate, removes owned dir only.
            let owned =
                TempPlanDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4).ok()?;
            let owned_path = owned.path.clone();
            assert_ne!(owned_path, colliding);
            let plan_path = owned.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
            assert!(load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).is_ok());
            drop(owned);
            assert!(!owned_path.exists());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            // 3. Early-error exit after exclusive creation (invalid YAML fails load):
            let owned_err =
                TempPlanDir::create_in(&sandbox.path, "audit", &AtomicU64::new(0), 4).ok()?;
            let err_path = owned_err.path.clone();
            let bad_plan = owned_err.write_plan("bad.yaml", "not: [valid")?;
            assert!(load_and_compile_plan(&bad_plan, PlanFilterMode::Runnable).is_err());
            drop(owned_err);
            assert!(!err_path.exists());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn collect_dir_contents(
        base: &Path,
        dir: &Path,
        map: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) -> Option<()> {
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.is_dir() {
                collect_dir_contents(base, &path, map)?;
            } else {
                let rel = path.strip_prefix(base).ok()?.to_string_lossy().replace('\\', "/");
                let bytes = fs::read(&path).ok()?;
                map.insert(rel, bytes);
            }
        }
        Some(())
    }

    fn snapshot_dir_contents(dir: &Path) -> Option<std::collections::BTreeMap<String, Vec<u8>>> {
        let mut map = std::collections::BTreeMap::new();
        collect_dir_contents(dir, dir, &mut map)?;
        Some(map)
    }

    #[test]
    fn refused_resume_and_fresh_run_leave_state_dir_byte_for_byte_unchanged() {
        use symbiote_runtime::EventLogStore as _;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("refused-non-mutating").ok()?;
            let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;

            // 1. Refused --resume on an empty directory must create zero files.
            let empty_state = tmp.path.join("empty-state");
            fs::create_dir_all(&empty_state).ok()?;
            let before_empty = snapshot_dir_contents(&empty_state)?;
            let empty_opts = RunPlanOptions {
                state_dir: Some(StateDirPath::try_new(empty_state.to_str()?.to_owned()).ok()?),
                resume: ResumeMode::Resume,
                ..base_options(plan_path.clone())
            };
            assert!(matches!(
                execute_plan_with_spawner(
                    &empty_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            assert_eq!(snapshot_dir_contents(&empty_state)?, before_empty);

            // 2. Refused --resume on a rejected-only event_log.jsonl (BUG-033 / PROOF-CANDIDATE-010)
            //    must NOT create contexts.jsonl or lock files.
            let staging = tmp.path.join("rejected-staging");
            let mut staging_log = symbiote_runtime::FileEventLogStore::open(&staging).ok()?;
            staging_log
                .persist_rejected(symbiote_event_log::EventId::try_new(1, 1).ok()?, "prior")
                .ok()?;
            drop(staging_log);
            let rej_state = tmp.path.join("rejected-only-state");
            fs::create_dir_all(&rej_state).ok()?;
            fs::copy(staging.join("event_log.jsonl"), rej_state.join("event_log.jsonl")).ok()?;
            let before_rej = snapshot_dir_contents(&rej_state)?;
            let rej_opts = RunPlanOptions {
                state_dir: Some(StateDirPath::try_new(rej_state.to_str()?.to_owned()).ok()?),
                resume: ResumeMode::Resume,
                ..base_options(plan_path.clone())
            };
            assert!(matches!(
                execute_plan_with_spawner(
                    &rej_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            assert_eq!(snapshot_dir_contents(&rej_state)?, before_rej);

            // 3. Refused fresh run-plan on a populated state dir must NOT mutate or create files.
            let fresh_opts = RunPlanOptions {
                state_dir: Some(StateDirPath::try_new(rej_state.to_str()?.to_owned()).ok()?),
                resume: ResumeMode::Fresh,
                ..base_options(plan_path)
            };
            assert!(matches!(
                execute_plan_with_spawner(
                    &fresh_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            assert_eq!(snapshot_dir_contents(&rej_state)?, before_rej);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn resume_enforces_provider_and_model_parity_and_preserves_legacy_absolute_bindings() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-provider-model").ok()?;
            let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
            let state_dir = tmp.state_dir("state")?;
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout(agy_ok("a-done"));
            let mut part1 = base_options(plan_path);
            part1.state_dir = Some(state_dir);
            part1.model =
                Some(symbiote_adapter_cli::ModelName::try_new("model-a".to_owned()).ok()?);
            part1.max_ticks = MaxTicks::const_new::<4>();
            assert_eq!(
                execute_plan_with_spawner(
                    &part1,
                    ThreadedProcessSpawner::new(fake),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<4>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );

            // 1. Resuming with a different provider fails closed.
            let mut bad_provider = part1.clone();
            bad_provider.resume = ResumeMode::Resume;
            bad_provider.provider = CliProviderChoice::Codex;
            bad_provider.max_ticks = MaxTicks::const_new::<32>();
            assert!(matches!(
                execute_plan_with_spawner(
                    &bad_provider,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "provider", .. })
            ));

            // 2. Resuming with missing or different model fails closed.
            let mut bad_model_none = part1.clone();
            bad_model_none.resume = ResumeMode::Resume;
            bad_model_none.model = None;
            bad_model_none.max_ticks = MaxTicks::const_new::<32>();
            assert!(matches!(
                execute_plan_with_spawner(
                    &bad_model_none,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "model", .. })
            ));

            let mut bad_model_other = part1.clone();
            bad_model_other.resume = ResumeMode::Resume;
            bad_model_other.model =
                Some(symbiote_adapter_cli::ModelName::try_new("model-b".to_owned()).ok()?);
            bad_model_other.max_ticks = MaxTicks::const_new::<32>();
            assert!(matches!(
                execute_plan_with_spawner(
                    &bad_model_other,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "model", .. })
            ));

            // 3. Stripping base_dir/provider/model (legacy absolute-path bindings) still resumes cleanly.
            let bindings_path = tmp.path.join("state/plan_bindings.json");
            let mut raw_val =
                serde_json::from_str::<Value>(&fs::read_to_string(&bindings_path).ok()?).ok()?;
            if let Some(obj) = raw_val.as_object_mut() {
                drop(obj.remove("base_dir"));
                drop(obj.remove("provider"));
                drop(obj.remove("model"));
            }
            fs::write(&bindings_path, serde_json::to_vec(&raw_val).ok()?).ok()?;

            let mut legacy_ok = part1;
            legacy_ok.resume = ResumeMode::Resume;
            legacy_ok.max_ticks = MaxTicks::const_new::<32>();
            let mut fake2 = FakeProcessRunner::new();
            fake2.push_stdout(agy_ok("b-done"));
            let resumed = execute_plan_with_spawner(
                &legacy_ok,
                ThreadedProcessSpawner::new(fake2),
                std::thread::sleep,
                |_| {},
            );
            assert!(matches!(resumed, Ok(PlanExecutionOutput::Executed(_))));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_whitespace_trimmed_working_dirs_and_rechecks_canonical_worktree_at_dispatch() {
        let checked = (|| -> Option<()> {
            // 1. Canonical path ending in ASCII whitespace fails closed instead of silently trimming.
            let tmp = TempPlanDir::new("ws-worktree").ok()?;
            let trailing_ws_dir = tmp.path.join("wt-trailing ");
            fs::create_dir(&trailing_ws_dir).ok()?;
            let trailing_plan = trailing_ws_dir.join("plan.yaml");
            fs::write(&trailing_plan, "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n")
                .ok()?;
            let trailing_plan_path = PlanPath::try_new(trailing_plan.to_str()?.to_owned()).ok()?;
            let ws_opts = base_options(trailing_plan_path);
            assert!(matches!(
                execute_plan_with_spawner(
                    &ws_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "plan_path", ref detail })
                    if detail.contains("ASCII whitespace")
            ));

            // 2. PinnedWorktreeSpawner rejects a pinned worktree swapped to a symlink or removed at dispatch.
            let pinned_dir = tmp.path.join("pinned");
            let other_dir = tmp.path.join("other");
            fs::create_dir(&pinned_dir).ok()?;
            fs::create_dir(&other_dir).ok()?;
            let canon_pinned = fs::canonicalize(&pinned_dir).ok()?;
            let mut spawner = super::super::PinnedWorktreeSpawner::new(
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                symbiote_runtime::ManualClock::new(),
            );
            let spec = CommandSpec {
                program: symbiote_adapter_cli::ProgramName::try_new("agy".to_owned()).ok()?,
                args: symbiote_adapter_cli::CommandArgs::empty(),
                stdin: symbiote_adapter_cli::CommandStdin::try_new(String::new()).ok()?,
                working_dir: Some(
                    symbiote_adapter_cli::WorkingDir::try_new(canon_pinned.to_str()?.to_owned())
                        .ok()?,
                ),
            };

            // Remove the pinned directory -> dispatch fails closed before calling inner spawner.
            fs::remove_dir(&pinned_dir).ok()?;
            assert!(matches!(
                spawner.spawn(&spec),
                Err(ProcessError::SpawnFailed { ref detail, .. }) if detail.contains("no longer exists")
            ));

            // Replace the pinned path with a symlink pointing to `other_dir` -> dispatch detects drift!
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&other_dir, &pinned_dir).ok()?;
                assert!(matches!(
                    spawner.spawn(&spec),
                    Err(ProcessError::SpawnFailed { ref detail, .. }) if detail.contains("drifted")
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone, Default)]
    struct TimeoutRecordingRunner {
        plain: Arc<Mutex<usize>>,
        timed: Arc<Mutex<Vec<symbiote_adapter_cli::CliTimeoutSecs>>>,
        cancellable_timed: Arc<Mutex<Vec<symbiote_adapter_cli::CliTimeoutSecs>>>,
    }

    impl ProcessRunner for TimeoutRecordingRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            if let Ok(mut count) = self.plain.lock() {
                *count += 1;
            }
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, agy_ok("plain"), String::new()))
        }

        fn run_with_timeout(
            &mut self,
            _spec: &CommandSpec,
            timeout: symbiote_adapter_cli::CliTimeoutSecs,
        ) -> Result<ProcessOutput, ProcessError> {
            if let Ok(mut calls) = self.timed.lock() {
                calls.push(timeout);
            }
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, agy_ok("timed"), String::new()))
        }

        fn run_cancellable_with_timeout(
            &mut self,
            _spec: &CommandSpec,
            timeout: symbiote_adapter_cli::CliTimeoutSecs,
            _cancelled: &std::sync::atomic::AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            if let Ok(mut calls) = self.cancellable_timed.lock() {
                calls.push(timeout);
            }
            Ok(Some(ProcessOutput::new(
                ProcessExit::SUCCESS,
                agy_ok("cancellable-timed"),
                String::new(),
            )))
        }
    }

    #[test]
    fn resume_uses_saved_task_timeout_for_the_worker_and_every_gate() {
        let tmp = TempPlanDir::new("saved-timeout").expect("create directory");
        let plan = tmp
            .write_plan("plan.yaml", "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
            .expect("write plan");
        let state = tmp.state_dir("state").expect("state directory");
        let command = crate::parse_cli_args([
            "run-plan",
            plan.as_str(),
            "--state-dir",
            state.as_str(),
            "--max-ticks",
            "1",
            "--task-timeout",
            "PT20M30S",
            "--gate-cmd",
            "true",
            "--gate-cmd",
            "true",
        ])
        .expect("parse plan");
        let runner = TimeoutRecordingRunner::default();
        let stopped = crate::execute_command_with(&command, runner.clone(), |_| None);
        assert!(matches!(stopped, Err(AppError::TickBudgetExceeded { .. })));
        assert!(runner.timed.lock().expect("recorded calls").is_empty());
        let path = tmp.path.join("state/plan_bindings.json");
        let saved = fs::read(&path).expect("read bindings");
        let bindings: Value = serde_json::from_slice(&saved).expect("bindings JSON");
        assert_eq!(bindings["task_timeout_secs"], 1_230);
        assert!(bindings.get("task_soft_limit").is_none());

        let mut resume = command;
        if let crate::CliCommand::RunPlan(opts) = &mut resume {
            opts.resume = ResumeMode::Resume;
            opts.max_ticks = MaxTicks::const_new::<64>();
            opts.task_timeout = Some("PT1H".parse().expect("one hour"));
        }
        let refused = crate::execute_command_with(&resume, runner.clone(), |_| None);
        assert!(matches!(refused, Err(AppError::InvalidConfig { field: "task_timeout", detail })
            if detail.contains("PT20M30S") && detail.contains("PT1H")));
        assert!(runner.timed.lock().expect("recorded calls").is_empty());
        assert_eq!(fs::read(&path).expect("read bindings"), saved);

        if let crate::CliCommand::RunPlan(opts) = &mut resume {
            opts.task_timeout = None;
        }
        let result = crate::execute_command_with(&resume, runner.clone(), |_| None);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            *runner.timed.lock().expect("recorded calls"),
            [symbiote_adapter_cli::CliTimeoutSecs::const_new::<1_230>(); 3]
        );
    }

    #[test]
    fn pinned_worktree_spawner_delegates_spawn_with_timeout_through_plan_execution() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("pinned-timeout").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let opts = base_options(plan_path);

            // 1. ThreadedProcessSpawner receives run_cancellable_with_timeout via PinnedWorktreeSpawner.
            let runner = TimeoutRecordingRunner::default();
            let output = execute_plan_with_spawner(
                &opts,
                ThreadedProcessSpawner::new(runner.clone()),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(output, PlanExecutionOutput::Executed(_)));
            assert_eq!(*runner.plain.lock().ok()?, 0);
            assert_eq!(runner.cancellable_timed.lock().ok()?.len(), 1);

            // 2. SyncRunnerSpawner via execute_command_with receives run_with_timeout (not plain run).
            let sync_runner = TimeoutRecordingRunner::default();
            let cmd = crate::CliCommand::RunPlan(opts);
            let rendered = crate::execute_command_with(&cmd, sync_runner.clone(), |_| None).ok()?;
            assert!(rendered.contains("timed"));
            assert_eq!(*sync_runner.plain.lock().ok()?, 0);
            assert_eq!(sync_runner.timed.lock().ok()?.len(), 1);

            // 3. PinnedWorktreeSpawner::spawn_with_timeout rejects a missing worktree before calling inner.
            let missing_dir = tmp.path.join("vanished");
            fs::create_dir(&missing_dir).ok()?;
            let canon_missing = fs::canonicalize(&missing_dir).ok()?;
            fs::remove_dir(&missing_dir).ok()?;
            let mut pinned = super::super::PinnedWorktreeSpawner::new(
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                symbiote_runtime::ManualClock::new(),
            );
            let bad_spec = CommandSpec {
                program: symbiote_adapter_cli::ProgramName::try_new("agy".to_owned()).ok()?,
                args: symbiote_adapter_cli::CommandArgs::empty(),
                stdin: symbiote_adapter_cli::CommandStdin::try_new(String::new()).ok()?,
                working_dir: Some(
                    symbiote_adapter_cli::WorkingDir::try_new(canon_missing.to_str()?.to_owned())
                        .ok()?,
                ),
            };
            assert!(matches!(
                pinned.spawn_with_timeout(
                    &bad_spec,
                    symbiote_adapter_cli::CliTimeoutSecs::const_new::<30>(),
                ),
                Err(ProcessError::SpawnFailed { ref detail, .. }) if detail.contains("no longer exists")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Debug, PartialEq, Eq)]
    struct StubPinnedProc;

    impl symbiote_adapter_cli::SpawnedProcess for StubPinnedProc {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(Some(ProcessOutput::new(
                ProcessExit::SUCCESS,
                "pinned-ok".to_owned(),
                String::new(),
            )))
        }
        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct ForwardingPinnedSpySpawner {
        ceiling: Option<symbiote_adapter_cli::CliTimeoutSecs>,
        last_budget_ms: Option<u64>,
        dispatch_calls: usize,
        fail_with_stop_handle: bool,
    }

    impl symbiote_adapter_cli::ProcessSpawner for ForwardingPinnedSpySpawner {
        type Handle = StubPinnedProc;

        fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
            self.ceiling
        }

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            self.dispatch_calls += 1;
            Ok(StubPinnedProc)
        }

        fn spawn_with_budget(
            &mut self,
            _spec: &CommandSpec,
            _timeout: symbiote_adapter_cli::CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<Self::Handle, ProcessError> {
            self.dispatch_calls += 1;
            self.last_budget_ms = Some(budget_ms);
            Ok(StubPinnedProc)
        }

        fn spawn_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            budget_ms: Option<u64>,
        ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
            self.dispatch_calls += 1;
            self.last_budget_ms = budget_ms;
            if self.fail_with_stop_handle {
                Err(symbiote_adapter_cli::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination("pinned still alive".to_owned()),
                    symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(StubPinnedProc)),
                ))
            } else {
                Ok(StubPinnedProc)
            }
        }
    }

    #[test]
    fn pinned_worktree_spawner_forwards_ceiling_budget_and_stop_handle() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("pinned-forward").ok()?;
            let canon_dir = fs::canonicalize(&tmp.path).ok()?;
            let ceiling = symbiote_adapter_cli::CliTimeoutSecs::const_new::<15>();
            let limit = symbiote_adapter_cli::CliTimeoutSecs::const_new::<9>();
            let valid_spec = CommandSpec {
                program: symbiote_adapter_cli::ProgramName::try_new("agy".to_owned()).ok()?,
                args: symbiote_adapter_cli::CommandArgs::empty(),
                stdin: symbiote_adapter_cli::CommandStdin::try_new(String::new()).ok()?,
                working_dir: Some(
                    symbiote_adapter_cli::WorkingDir::try_new(canon_dir.to_str()?.to_owned())
                        .ok()?,
                ),
            };

            // Validation delay of 56ms is deducted from remaining budget before dispatch.
            let clock = Arc::new(symbiote_runtime::ManualClock::new());
            let mut pinned = super::super::PinnedWorktreeSpawner::new(
                ForwardingPinnedSpySpawner { ceiling: Some(ceiling), ..Default::default() },
                SteppingTestClock::new(Arc::clone(&clock), 56),
            );
            assert_eq!(pinned.max_timeout(), Some(ceiling));
            assert!(pinned.spawn_with_budget(&valid_spec, limit, 456).is_ok());
            assert_eq!(pinned.inner.last_budget_ms, Some(400));
            assert!(pinned.spawn_with_stop_handle(&valid_spec, Some(limit), Some(789)).is_ok());
            assert_eq!(pinned.inner.last_budget_ms, Some(733));
            assert_eq!(pinned.inner.dispatch_calls, 2);

            // Validation taking 30ms when only 10ms remain rejects pre-dispatch with TimedOut.
            let mut exhausted = super::super::PinnedWorktreeSpawner::new(
                ForwardingPinnedSpySpawner { ceiling: Some(ceiling), ..Default::default() },
                SteppingTestClock::new(Arc::clone(&clock), 30),
            );
            assert_eq!(
                exhausted.spawn_with_budget(&valid_spec, limit, 10),
                Err(ProcessError::TimedOut { timeout: limit })
            );
            assert!(matches!(
                exhausted.spawn_with_stop_handle(&valid_spec, Some(limit), Some(10)),
                Err(symbiote_adapter_cli::ProcessFailure::Terminal(
                    ProcessError::TimedOut { timeout }
                )) if timeout == limit
            ));
            assert_eq!(exhausted.inner.dispatch_calls, 0);

            // Zero initial budget rejects immediately before validation or dispatch.
            assert_eq!(
                pinned.spawn_with_budget(&valid_spec, limit, 0),
                Err(ProcessError::TimedOut { timeout: limit })
            );

            pinned.inner.fail_with_stop_handle = true;
            assert!(matches!(
                pinned.spawn_with_stop_handle(&valid_spec, Some(limit), Some(321)),
                Err(symbiote_adapter_cli::ProcessFailure::Unconfirmed {
                    error: ProcessError::UnconfirmedTermination(_),
                    stop_handle: Some(_)
                })
            ));
            assert_eq!(pinned.inner.last_budget_ms, Some(265));

            // Unbounded spawner (max_timeout() == None) forwards None budgets cleanly.
            let mut unbounded = super::super::PinnedWorktreeSpawner::new(
                ForwardingPinnedSpySpawner::default(),
                Arc::clone(&clock),
            );
            assert!(
                unbounded
                    .spawn_with_env_policy(
                        &valid_spec,
                        &symbiote_adapter_cli::ChildEnvPolicy::minimal(),
                        None,
                        None,
                    )
                    .is_ok()
            );
            assert!(unbounded.spawn_with_stop_handle(&valid_spec, None, None).is_ok());
            assert!(unbounded.spawn(&valid_spec).is_ok());

            // Missing directory fails before reaching inner spawner for both budget & stop paths.
            let missing = tmp.path.join("gone");
            fs::create_dir(&missing).ok()?;
            let canon_missing = fs::canonicalize(&missing).ok()?;
            fs::remove_dir(&missing).ok()?;
            let bad_spec = CommandSpec {
                working_dir: Some(
                    symbiote_adapter_cli::WorkingDir::try_new(canon_missing.to_str()?.to_owned())
                        .ok()?,
                ),
                ..valid_spec
            };
            assert!(pinned.spawn_with_budget(&bad_spec, limit, 100).is_err());
            assert!(matches!(
                pinned.spawn_with_stop_handle(&bad_spec, Some(limit), Some(100)),
                Err(symbiote_adapter_cli::ProcessFailure::Terminal(
                    ProcessError::SpawnFailed { .. }
                ))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fresh_run_accepts_existing_empty_state_dir_and_rejects_non_empty_dirs() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("fresh-empty-state").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;

            // 1. Existing completely empty directory succeeds on fresh run-plan.
            let empty_dir = tmp.path.join("preexisting-empty");
            fs::create_dir(&empty_dir).ok()?;
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(agy_ok("empty-dir-ok"));
            let opts = RunPlanOptions {
                state_dir: Some(StateDirPath::try_new(empty_dir.to_str()?.to_owned()).ok()?),
                resume: ResumeMode::Fresh,
                ..base_options(plan_path.clone())
            };
            let output = execute_plan_with_spawner(
                &opts,
                ThreadedProcessSpawner::new(runner),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(output, PlanExecutionOutput::Executed(_)));

            // 2. Existing non-empty directory (stray file) fails closed byte-for-byte unchanged.
            let stray_dir = tmp.path.join("non-empty-stray");
            fs::create_dir(&stray_dir).ok()?;
            fs::write(stray_dir.join("notes.txt"), b"keep me").ok()?;
            let before_stray = snapshot_dir_contents(&stray_dir)?;
            let stray_opts = RunPlanOptions {
                state_dir: Some(StateDirPath::try_new(stray_dir.to_str()?.to_owned()).ok()?),
                resume: ResumeMode::Fresh,
                ..base_options(plan_path.clone())
            };
            assert!(matches!(
                execute_plan_with_spawner(
                    &stray_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("not empty")
            ));
            assert_eq!(snapshot_dir_contents(&stray_dir)?, before_stray);

            // 3. Existing directory with empty event_log.jsonl + exhausted watermark contexts.jsonl
            //    fails closed under the guard via ContextError::LimitExceeded without mutating disk.
            let watermark_dir = tmp.path.join("watermark-only");
            fs::create_dir(&watermark_dir).ok()?;
            fs::write(watermark_dir.join("event_log.jsonl"), b"").ok()?;
            fs::write(
                watermark_dir.join("contexts.jsonl"),
                b"{\"kind\":\"watermark\",\"next_id\":null}\n",
            )
            .ok()?;
            let before_wm = snapshot_dir_contents(&watermark_dir)?;
            let wm_opts = RunPlanOptions {
                state_dir: Some(StateDirPath::try_new(watermark_dir.to_str()?.to_owned()).ok()?),
                resume: ResumeMode::Fresh,
                ..base_options(plan_path.clone())
            };
            assert!(matches!(
                execute_plan_with_spawner(
                    &wm_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Context(
                    symbiote_context::ContextError::LimitExceeded
                )))
            ));
            assert_eq!(snapshot_dir_contents(&watermark_dir)?, before_wm);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fresh_run_starts_over_unstarted_leftovers_and_cleans_proven_temps() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("fresh-unstarted-leftovers").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let opts = base_options(plan_path.clone());
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;

            let torn_dir = tmp.path.join("unstarted-torn-leftovers");
            fs::create_dir(&torn_dir).ok()?;
            fs::write(torn_dir.join("event_log.jsonl"), b"{\"kind\":\"accepted\",\"torn").ok()?;
            fs::write(
                torn_dir.join("contexts.jsonl"),
                b"{\"format_version\":2,\"kind\":\"entry\",\"id\":1,\"context\":[\"prior\"]}\n",
            )
            .ok()?;
            fs::write(torn_dir.join("plan_bindings.json"), encoded.as_bytes()).ok()?;
            fs::create_dir(torn_dir.join("artifacts")).ok()?;
            fs::write(torn_dir.join(".plan_bindings.json.tmp.1.1"), b"{\"format_version\":2")
                .ok()?;
            fs::write(torn_dir.join(".event_log.jsonl.tmp.1.0"), b"").ok()?;
            fs::write(torn_dir.join(".contexts.jsonl.tmp.1.0"), b"").ok()?;
            let torn_state = StateDirPath::try_new(torn_dir.to_str()?.to_owned()).ok()?;
            let mut torn_runner = FakeProcessRunner::new();
            torn_runner.push_stdout(agy_ok("started-after-torn"));
            let torn_opts = RunPlanOptions {
                state_dir: Some(torn_state),
                resume: ResumeMode::Fresh,
                ..base_options(plan_path.clone())
            };
            let torn_out = execute_plan_with_spawner(
                &torn_opts,
                ThreadedProcessSpawner::new(torn_runner),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(torn_out, PlanExecutionOutput::Executed(_)));
            assert!(!torn_dir.join(".plan_bindings.json.tmp.1.1").exists());
            assert!(!torn_dir.join(".event_log.jsonl.tmp.1.0").exists());
            assert!(!torn_dir.join(".contexts.jsonl.tmp.1.0").exists());

            let log_tmp_dir = tmp.path.join("unstarted-log-temp-collision");
            fs::create_dir(&log_tmp_dir).ok()?;
            fs::write(log_tmp_dir.join(".event_log.jsonl.tmp.1.0"), b"").ok()?;
            fs::write(log_tmp_dir.join(".event_log.jsonl.tmp.1.1"), b"").ok()?;
            let log_tmp_state = StateDirPath::try_new(log_tmp_dir.to_str()?.to_owned()).ok()?;
            let manual_temp =
                symbiote_runtime::ManualTempIdPort::new(&tmp.path, std::num::NonZeroU32::MIN);
            let mut log_tmp_runner = FakeProcessRunner::new();
            log_tmp_runner.push_stdout(agy_ok("log-temp-ok"));
            let log_tmp_opts = RunPlanOptions {
                state_dir: Some(log_tmp_state),
                resume: ResumeMode::Fresh,
                ..base_options(plan_path)
            };
            let log_tmp_out = execute_plan_with_spawner_clock_and_temp_id(
                &log_tmp_opts,
                ThreadedProcessSpawner::new(log_tmp_runner),
                symbiote_runtime::ManualClock::new(),
                manual_temp,
                |_| {},
                |_| {},
            )
            .ok()?;
            assert!(matches!(log_tmp_out, PlanExecutionOutput::Executed(_)));
            assert!(!log_tmp_dir.join(".event_log.jsonl.tmp.1.0").exists());
            assert!(!log_tmp_dir.join(".event_log.jsonl.tmp.1.1").exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fresh_run_refuses_invalid_leftovers_and_symlinks_without_mutating() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("fresh-invalid-leftovers").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let opts = base_options(plan_path.clone());
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;

            let user_artifacts_dir = tmp.path.join("user-artifacts-nonempty");
            fs::create_dir_all(user_artifacts_dir.join("artifacts")).ok()?;
            fs::write(user_artifacts_dir.join("event_log.jsonl"), b"").ok()?;
            fs::write(user_artifacts_dir.join("artifacts/user.txt"), b"keep").ok()?;
            let before_ua = snapshot_dir_contents(&user_artifacts_dir)?;
            let ua_state = StateDirPath::try_new(user_artifacts_dir.to_str()?.to_owned()).ok()?;
            assert!(matches!(
                super::super::validate_fresh_state_readonly(&ua_state),
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("not empty")
            ));
            assert_eq!(snapshot_dir_contents(&user_artifacts_dir)?, before_ua);

            let corrupt_ctx_dir = tmp.path.join("corrupt-ctx-beside-empty-ev");
            fs::create_dir(&corrupt_ctx_dir).ok()?;
            fs::write(corrupt_ctx_dir.join("event_log.jsonl"), b"").ok()?;
            fs::write(corrupt_ctx_dir.join("contexts.jsonl"), b"not-json\n").ok()?;
            let corrupt_ctx_state =
                StateDirPath::try_new(corrupt_ctx_dir.to_str()?.to_owned()).ok()?;
            assert!(matches!(
                super::super::validate_fresh_state_readonly(&corrupt_ctx_state),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
            ));

            let bad_temps_dir = tmp.path.join("bad-temps");
            fs::create_dir(&bad_temps_dir).ok()?;
            fs::write(bad_temps_dir.join("event_log.jsonl"), b"").ok()?;
            fs::write(bad_temps_dir.join(".event_log.jsonl.tmp.1.1"), b"nonempty").ok()?;
            let bad_temps_state = StateDirPath::try_new(bad_temps_dir.to_str()?.to_owned()).ok()?;
            assert!(super::super::validate_fresh_state_readonly(&bad_temps_state).is_err());
            fs::remove_file(bad_temps_dir.join(".event_log.jsonl.tmp.1.1")).ok()?;
            fs::write(bad_temps_dir.join(".plan_bindings.json.tmp.1.1"), b"not-json").ok()?;
            assert!(super::super::validate_fresh_state_readonly(&bad_temps_state).is_err());
            let oversized_path = bad_temps_dir.join(".plan_bindings.json.tmp.1.1");
            let oversized =
                fs::OpenOptions::new().write(true).truncate(true).open(&oversized_path).ok()?;
            oversized
                .set_len(u64::try_from(super::super::MAX_PLAN_BINDINGS_BYTES + 1).ok()?)
                .ok()?;
            drop(oversized);
            assert!(super::super::validate_fresh_state_readonly(&bad_temps_state).is_err());
            fs::remove_file(&oversized_path).ok()?;
            fs::write(bad_temps_dir.join("plan_bindings.json"), b"corrupt").ok()?;
            assert!(super::super::validate_fresh_state_readonly(&bad_temps_state).is_err());

            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;
                let sym_dir = tmp.path.join("symlink-bindings");
                fs::create_dir(&sym_dir).ok()?;
                let outside_bindings = tmp.path.join("outside-bindings.json");
                fs::write(&outside_bindings, encoded.as_bytes()).ok()?;
                fs::write(sym_dir.join("event_log.jsonl"), b"").ok()?;
                symlink(&outside_bindings, sym_dir.join("plan_bindings.json")).ok()?;
                let sym_state = StateDirPath::try_new(sym_dir.to_str()?.to_owned()).ok()?;
                assert!(super::super::validate_fresh_state_readonly(&sym_state).is_err());

                let sym_ctx_dir = tmp.path.join("symlink-ctx-no-ev");
                fs::create_dir(&sym_ctx_dir).ok()?;
                let outside_empty = tmp.path.join("outside-empty.jsonl");
                fs::write(&outside_empty, b"").ok()?;
                symlink(&outside_empty, sym_ctx_dir.join("contexts.jsonl")).ok()?;
                let sym_ctx_state = StateDirPath::try_new(sym_ctx_dir.to_str()?.to_owned()).ok()?;
                assert!(super::super::validate_fresh_state_readonly(&sym_ctx_state).is_err());
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fresh_run_bindings_replacement_and_temp_cleanup_respect_inode_races() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("fresh-replace-and-temp-races").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let opts = base_options(plan_path.clone());
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let init_ctx = super::super::initial_plan_context(&opts).ok()?;

            let replace_race_dir = tmp.path.join("replace-bindings-race");
            fs::create_dir(&replace_race_dir).ok()?;
            fs::write(replace_race_dir.join("event_log.jsonl"), b"").ok()?;
            fs::write(replace_race_dir.join("plan_bindings.json"), encoded.as_bytes()).ok()?;
            let replace_race_state =
                StateDirPath::try_new(replace_race_dir.to_str()?.to_owned()).ok()?;
            let race_res = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &replace_race_state,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |canonical_dir| {
                    let target = canonical_dir.join("plan_bindings.json");
                    let staged = canonical_dir.join(".plan_bindings.race-swap");
                    fs::write(&staged, br#"{"raced":true}"#)
                        .and_then(|()| fs::rename(&staged, &target))
                        .map_err(|err| AppError::Io {
                            operation: "replace target bindings",
                            detail: err.to_string(),
                        })
                },
            );
            assert!(matches!(
                race_res,
                Err(AppError::Io { operation: "atomically publish plan bindings file", .. })
            ));
            assert_eq!(
                fs::read(replace_race_dir.join("plan_bindings.json")).ok().as_deref(),
                Some(&br#"{"raced":true}"#[..])
            );

            let tmp_race_dir = tmp.path.join("temp-cleanup-race");
            fs::create_dir(&tmp_race_dir).ok()?;
            fs::write(tmp_race_dir.join("event_log.jsonl"), b"").ok()?;
            fs::write(tmp_race_dir.join(".plan_bindings.json.tmp.9.9"), b"{\"format_version\":2")
                .ok()?;
            let tmp_race_state = StateDirPath::try_new(tmp_race_dir.to_str()?.to_owned()).ok()?;
            let tmp_mismatch = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &tmp_race_state,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |canonical_dir| {
                    let target = canonical_dir.join(".plan_bindings.json.tmp.9.9");
                    let staged = canonical_dir.join(".temp.race-swap");
                    fs::write(&staged, b"user-replacement")
                        .and_then(|()| fs::rename(&staged, &target))
                        .map_err(|err| AppError::Io {
                            operation: "swap temp file",
                            detail: err.to_string(),
                        })
                },
            );
            assert!(matches!(
                tmp_mismatch,
                Err(AppError::Io { operation: "remove leftover temporary file", .. })
            ));
            assert_eq!(
                fs::read(tmp_race_dir.join(".plan_bindings.json.tmp.9.9")).ok().as_deref(),
                Some(&b"user-replacement"[..])
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fresh_run_temp_cleanup_handles_vanished_temp_and_sync_error() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("fresh-temp-sync-err").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let opts = base_options(plan_path.clone());
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let init_ctx = super::super::initial_plan_context(&opts).ok()?;

            let tmp_vanish_dir = tmp.path.join("temp-cleanup-vanish");
            fs::create_dir(&tmp_vanish_dir).ok()?;
            fs::write(tmp_vanish_dir.join("event_log.jsonl"), b"").ok()?;
            fs::write(tmp_vanish_dir.join(".plan_bindings.json.tmp.8.8"), b"").ok()?;
            let tmp_vanish_state =
                StateDirPath::try_new(tmp_vanish_dir.to_str()?.to_owned()).ok()?;
            let vanished = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &tmp_vanish_state,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |canonical_dir| {
                    fs::remove_file(canonical_dir.join(".plan_bindings.json.tmp.8.8")).map_err(
                        |err| AppError::Io {
                            operation: "pre-unlink temp",
                            detail: err.to_string(),
                        },
                    )
                },
            );
            assert!(vanished.is_ok());
            drop(vanished);

            let tmp_sync_dir = tmp.path.join("temp-cleanup-sync-err");
            fs::create_dir(&tmp_sync_dir).ok()?;
            fs::write(tmp_sync_dir.join("event_log.jsonl"), b"").ok()?;
            fs::write(tmp_sync_dir.join(".plan_bindings.json.tmp.7.7"), b"").ok()?;
            let tmp_sync_state = StateDirPath::try_new(tmp_sync_dir.to_str()?.to_owned()).ok()?;
            let sync_fail = super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                &tmp_sync_state,
                &encoded,
                &init_ctx,
                || {},
                |_| Ok(()),
                |_| Ok(()),
                |_, _| Err(AppError::Io { operation: "sync", detail: "boom".to_owned() }),
            );
            assert!(matches!(sync_fail, Err(AppError::Io { operation: "sync", .. })));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn save_plan_bindings_propagates_parent_directory_fsync_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-dir-sync").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let state_dir = tmp.path.join("state");
            fs::create_dir(&state_dir).ok()?;

            let mut sync_calls = 0usize;
            let err = super::super::save_plan_bindings_with_dir_sync(
                &state_dir,
                &bindings,
                |anchor, dir| {
                    sync_calls += 1;
                    if sync_calls == 1 {
                        Err(AppError::Io {
                            operation: "sync plan bindings directory",
                            detail: format!("`{}`: simulated EIO", dir.display()),
                        })
                    } else {
                        anchor.sync_all(dir)
                    }
                },
            );
            assert_eq!(sync_calls, 2);
            assert!(matches!(
                err,
                Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                    if detail.contains("simulated EIO")
            ));
            assert!(!state_dir.join("plan_bindings.json").exists());

            // Rollback directory-sync failure is propagated alongside the primary sync error.
            let mut fail_both_calls = 0usize;
            let err_both =
                super::super::save_plan_bindings_with_dir_sync(&state_dir, &bindings, |_, dir| {
                    fail_both_calls += 1;
                    if fail_both_calls == 1 {
                        Err(AppError::Io {
                            operation: "sync plan bindings directory",
                            detail: format!("`{}`: primary EIO", dir.display()),
                        })
                    } else {
                        Err(AppError::Io {
                            operation: "sync plan bindings directory",
                            detail: format!("`{}`: rollback EIO", dir.display()),
                        })
                    }
                });
            assert_eq!(fail_both_calls, 2);
            assert!(matches!(
                err_both,
                Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                    if detail.contains("primary EIO")
                        && detail.contains("sync directory after rollback")
                        && detail.contains("rollback EIO")
            ));
            assert!(!state_dir.join("plan_bindings.json").exists());

            #[cfg(unix)]
            {
                let vanished_dir = tmp.path.join("vanished-sync-dir");
                fs::create_dir(&vanished_dir).ok()?;
                let vanished_anchor = super::super::PlanDirAnchor::open(&vanished_dir).ok()?;
                assert!(matches!(
                    vanished_anchor.sync_all_with(&vanished_dir, |_| {
                        Err(io::Error::other("fd sync fail"))
                    }),
                    Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                        if detail.contains("fd sync fail")
                ));
                fs::remove_dir(&vanished_dir).ok()?;
                assert_eq!(vanished_anchor.sync_all(&vanished_dir), Ok(()));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn save_plan_bindings_surfaces_write_and_unlink_cleanup_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-write-cleanup").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let state_dir = tmp.path.join("state");
            fs::create_dir(&state_dir).ok()?;
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let bindings_path = state_dir.join("plan_bindings.json");

            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_ops(
                    &state_dir,
                    &encoded,
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: |_: &mut fs::File, _: &[u8]| {
                            Err(io::Error::other("simulated write fail"))
                        },
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: super::super::remove_plan_path,
                    },
                ),
                Err(AppError::Io { operation: "write temporary plan bindings file", ref detail })
                    if detail.contains("simulated write fail")
            ));
            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_ops(
                    &state_dir,
                    &encoded,
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: |_: &mut fs::File, _: &[u8]| {
                            Err(io::Error::other("simulated write fail"))
                        },
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: |_: &Path| Err(io::Error::other("tmp unlink denied")),
                    },
                ),
                Err(AppError::Io { operation: "write temporary plan bindings file", ref detail })
                    if detail.contains("tmp unlink denied")
            ));
            let mut unlink_rb_sync_calls = 0usize;
            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_ops(
                    &state_dir,
                    &encoded,
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: |anchor: &super::super::PlanDirAnchor, d: &Path| {
                            unlink_rb_sync_calls += 1;
                            anchor.sync_all(d)
                        },
                        remove: |p: &Path| {
                            if p == bindings_path {
                                fs::remove_file(p)
                            } else {
                                Err(io::Error::other("tmp remove denied"))
                            }
                        },
                    },
                ),
                Err(AppError::Io { operation: "remove temporary plan bindings file", ref detail })
                    if detail.contains("tmp remove denied")
            ));
            assert_eq!(unlink_rb_sync_calls, 1);
            assert!(!bindings_path.exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_plan_bindings_encode_read_and_anchor_error_paths() {
        struct FailingReader;
        impl io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("simulated read fail"))
            }
        }

        fn failing_serialize(
            _: &super::super::PersistedPlanBindings,
        ) -> serde_json::Result<Vec<u8>> {
            Err(serde::ser::Error::custom("simulated encode fail"))
        }

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-io-error-paths").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;

            // 1. try_encode_with propagates serializer failure as InvalidConfig.
            assert!(matches!(
                super::super::SerializedPlanBindings::try_encode_with(
                    &bindings,
                    failing_serialize,
                ),
                Err(AppError::InvalidConfig { field: "plan_bindings", ref detail })
                    if detail.contains("simulated encode fail")
            ));

            // 2. read_bounded_plan_bindings propagates io::Read failure.
            let mut reader = FailingReader;
            assert!(matches!(
                super::super::bindings::read_bounded_plan_bindings(
                    &mut reader,
                    &tmp.path.join("plan_bindings.json"),
                ),
                Err(AppError::Io { operation: "read plan bindings file", ref detail })
                    if detail.contains("simulated read fail")
            ));

            // 3. save_plan_bindings_bytes_with_anchor_and_ops fails closed on mismatched anchor
            //    and on non-directory state_dir where temp-file creation fails with ENOTDIR.
            #[cfg(unix)]
            {
                let dir_a = tmp.path.join("dir-a");
                let dir_b = tmp.path.join("dir-b");
                fs::create_dir(&dir_a).ok()?;
                fs::create_dir(&dir_b).ok()?;
                let anchor_a = super::super::PlanDirAnchor::open(&dir_a).ok()?;
                assert!(matches!(
                    super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                        &dir_b,
                        &anchor_a,
                        &encoded,
                        |_| {},
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: super::super::write_and_sync_plan_file,
                            sync_dir: super::super::PlanDirAnchor::sync_all,
                            remove: super::super::remove_plan_path,
                        },
                    ),
                    Err(AppError::Io { operation: "verify plan state directory", .. })
                ));

                let not_a_dir = tmp.path.join("not-a-dir");
                fs::write(&not_a_dir, b"file").ok()?;
                let file_anchor = super::super::PlanDirAnchor::open(&not_a_dir).ok()?;
                assert!(matches!(
                    super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                        &not_a_dir,
                        &file_anchor,
                        &encoded,
                        |_| {},
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: super::super::write_and_sync_plan_file,
                            sync_dir: super::super::PlanDirAnchor::sync_all,
                            remove: super::super::remove_plan_path,
                        },
                    ),
                    Err(AppError::Io { operation: "create temporary plan bindings file", .. })
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_plan_bindings_save_wrapper_error_paths() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-wrapper-errors").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let mut bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;

            let missing_dir = tmp.path.join("does-not-exist");
            let ops_dir = tmp.path.join("ops-dir");
            fs::create_dir(&ops_dir).ok()?;
            assert_eq!(
                super::super::save_plan_bindings_bytes_with_ops(
                    &ops_dir,
                    &encoded,
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: super::super::remove_plan_path,
                    },
                ),
                Ok(())
            );
            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_ops(
                    &missing_dir,
                    &encoded,
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: super::super::remove_plan_path,
                    },
                ),
                Err(AppError::Io { operation: "open plan state directory", .. })
            ));

            let sync_dir = tmp.path.join("sync-dir");
            fs::create_dir(&sync_dir).ok()?;
            assert_eq!(
                super::super::bindings::save_plan_bindings_bytes_with_dir_sync(
                    &sync_dir,
                    &encoded,
                    super::super::PlanDirAnchor::sync_all,
                ),
                Ok(())
            );
            assert!(matches!(
                super::super::bindings::save_plan_bindings_bytes_with_dir_sync(
                    &missing_dir,
                    &encoded,
                    super::super::PlanDirAnchor::sync_all,
                ),
                Err(AppError::Io { operation: "open plan state directory", .. })
            ));

            let wrap_dir = tmp.path.join("wrap-dir");
            fs::create_dir(&wrap_dir).ok()?;
            assert_eq!(
                super::super::save_plan_bindings_with_dir_sync(
                    &wrap_dir,
                    &bindings,
                    super::super::PlanDirAnchor::sync_all,
                ),
                Ok(())
            );
            if let Some(first) = bindings.bindings.first_mut() {
                first.description = Some("x".repeat(super::super::MAX_PLAN_BINDINGS_BYTES + 1));
            }
            assert!(matches!(
                super::super::save_plan_bindings_with_dir_sync(
                    &wrap_dir,
                    &bindings,
                    super::super::PlanDirAnchor::sync_all,
                ),
                Err(AppError::InvalidConfig { field: "plan_bindings", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn save_plan_bindings_surfaces_target_rollback_and_post_link_cleanup_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-rollback-cleanup").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let state_dir = tmp.path.join("state");
            fs::create_dir(&state_dir).ok()?;
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let bindings_path = state_dir.join("plan_bindings.json");

            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_ops(
                    &state_dir,
                    &encoded,
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: |_: &Path| Err(io::Error::other("all removes denied")),
                    },
                ),
                Err(AppError::Io { operation: "remove temporary plan bindings file", ref detail })
                    if detail.contains("all removes denied") && detail.contains("roll back")
            ));
            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_ops(
                    &state_dir,
                    &encoded,
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: |_: &Path| Err(io::Error::other("post-link tmp remove denied")),
                    },
                ),
                Err(AppError::Io { operation: "atomically publish plan bindings file", ref detail })
                    if detail.contains("post-link tmp remove denied")
            ));
            fs::remove_file(&bindings_path).ok()?;
            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_ops(
                    &state_dir,
                    &encoded,
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: |_: &super::super::PlanDirAnchor, dir: &Path| Err(
                            AppError::Io {
                                operation: "sync plan bindings directory",
                                detail: format!("`{}`: simulated sync err", dir.display()),
                            }
                        ),
                        remove: |p: &Path| {
                            if p == bindings_path {
                                Err(io::Error::other("target rollback denied"))
                            } else {
                                fs::remove_file(p)
                            }
                        },
                    },
                ),
                Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                    if detail.contains("simulated sync err")
                        && detail.contains("target rollback denied")
            ));
            assert!(
                super::super::remove_plan_file_ignoring_not_found_with(
                    &bindings_path,
                    |_: &Path| Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                )
                .is_ok()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fresh_startup_validates_initial_context_bounds_before_writing_plan_bindings() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("ctx-before-bindings").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let state_path = tmp.path.join("state");
            fs::create_dir(&state_path).ok()?;
            let state_dir = tmp.state_dir("state")?;
            let bindings_path = state_path.join("plan_bindings.json");
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let empty_snap = symbiote_runtime::EventLogSnapshot::new();

            // 1. Production fresh-state guard rejects an exhausted ContextStore watermark
            //    before any logs or plan_bindings.json are created.
            let exhausted =
                symbiote_context::ContextStore::<String>::from_entries_with_next_id([], None)
                    .ok()?;
            let small_ctx = symbiote_context::Context::try_new(vec!["init".to_owned()]).ok()?;
            assert!(matches!(
                super::super::validate_fresh_state_under_guard(
                    &state_dir,
                    &state_path,
                    &empty_snap,
                    &exhausted,
                    &small_ctx,
                ),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Context(
                    symbiote_context::ContextError::LimitExceeded
                )))
            ));
            assert!(!bindings_path.exists());

            // 2. Oversized initial Context (> MAX_CONTEXT_TOTAL_BYTES) is rejected by construction
            //    before startup can even open logs or write plan_bindings.json.
            let _ = &encoded;
            assert_eq!(
                symbiote_context::Context::try_new(vec![
                    "x".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES + 1),
                ]),
                Err(symbiote_context::ContextError::ByteLimitExceeded)
            );
            assert!(!bindings_path.exists());
            assert!(!state_path.join("event_log.jsonl").exists());
            assert!(!state_path.join("contexts.jsonl").exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn full_fresh_startup_invokes_under_lock_guard_after_readonly_preflight() {
        use symbiote_runtime::EventLogStore as _;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("full-startup-under-guard").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let small_ctx = symbiote_context::Context::try_new(vec!["init".to_owned()]).ok()?;

            // 1. Full startup path MUST invoke validate_fresh_state_under_guard under the
            //    session locks when the directory becomes populated after readonly preflight.
            let raced_dir = tmp.path.join("raced-nonempty");
            fs::create_dir(&raced_dir).ok()?;
            let raced_state = tmp.state_dir("raced-nonempty")?;
            let competing_bindings = raced_dir.join("plan_bindings.json");
            let mut after_guard_called = false;
            let mut before_commit_called = false;
            let raced_res = super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                &raced_state,
                &encoded,
                &small_ctx,
                || {
                    drop(fs::write(&competing_bindings, b"{\"raced\":true}"));
                },
                |_| {
                    after_guard_called = true;
                    Ok(())
                },
                |_| {
                    before_commit_called = true;
                    Ok(())
                },
            );
            assert!(matches!(
                raced_res,
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("not empty")
            ));
            assert!(!after_guard_called);
            assert!(!before_commit_called);
            assert!(!raced_dir.join("event_log.jsonl").exists());
            assert!(!raced_dir.join("contexts.jsonl").exists());
            assert_eq!(
                fs::read(&competing_bindings).ok().as_deref(),
                Some(&b"{\"raced\":true}"[..])
            );

            // 2. Full startup path rejects a non-empty event log snapshot raced in after
            //    readonly preflight before materializing contexts or plan bindings.
            let raced_ev_dir = tmp.path.join("raced-event-log");
            fs::create_dir(&raced_ev_dir).ok()?;
            let raced_ev_state = tmp.state_dir("raced-event-log")?;
            let mut ev_after_guard = false;
            let raced_ev_res =
                super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                    &raced_ev_state,
                    &encoded,
                    &small_ctx,
                    || {
                        if let Ok(mut store) =
                            symbiote_runtime::FileEventLogStore::open(&raced_ev_dir)
                            && let Ok(id) = symbiote_event_log::EventId::try_new(1, 1)
                        {
                            let _ = store.persist_rejected(id, "raced");
                        }
                    },
                    |_| {
                        ev_after_guard = true;
                        Ok(())
                    },
                    |_| Ok(()),
                );
            assert!(matches!(
                raced_ev_res,
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("already contains an event log")
            ));
            assert!(!ev_after_guard);
            assert!(!raced_ev_dir.join("contexts.jsonl").exists());
            assert!(!raced_ev_dir.join("plan_bindings.json").exists());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn full_fresh_startup_observes_exclusive_lock_contention() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("full-startup-lock-contention").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let small_ctx = symbiote_context::Context::try_new(vec!["init".to_owned()]).ok()?;

            // 1. A live writer holding event_log.jsonl lock after readonly preflight causes
            //    lock contention (proving the guard acquires the OS lock rather than
            //    performing a second read-only validation).
            let contended_dir = tmp.path.join("raced-contended-lock");
            fs::create_dir(&contended_dir).ok()?;
            let contended_state = tmp.state_dir("raced-contended-lock")?;
            let mut live_holder: Option<symbiote_runtime::FileEventLogStore> = None;
            let mut contended_after_guard = false;
            let contended_res =
                super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                    &contended_state,
                    &encoded,
                    &small_ctx,
                    || {
                        live_holder =
                            symbiote_runtime::FileEventLogStore::open(&contended_dir).ok();
                    },
                    |_| {
                        contended_after_guard = true;
                        Ok(())
                    },
                    |_| Ok(()),
                );
            assert!(live_holder.is_some());
            assert!(matches!(
                contended_res,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::LockHeld
                )))
            ));
            assert!(!contended_after_guard);
            assert!(!contended_dir.join("contexts.jsonl").exists());
            assert!(!contended_dir.join("plan_bindings.json").exists());
            drop(live_holder);

            // 2. Inside the guarded commit operation, probing either session log with a second
            //    handle observes active exclusive lock contention (WouldBlock).
            let locked_dir = tmp.path.join("observe-held-locks");
            fs::create_dir(&locked_dir).ok()?;
            let locked_state = tmp.state_dir("observe-held-locks")?;
            let mut observed_event_lock = false;
            let mut observed_context_lock = false;
            let (ev_store, ctx_log, _) =
                super::super::open_fresh_persistent_logs_and_bindings_with_race_hooks(
                    &locked_state,
                    &encoded,
                    &small_ctx,
                    || {},
                    |_| Ok(()),
                    |canonical_dir| {
                        let ev_probe = fs::OpenOptions::new()
                            .read(true)
                            .append(true)
                            .open(canonical_dir.join("event_log.jsonl"))
                            .map_err(|err| AppError::Io {
                                operation: "probe event log lock",
                                detail: err.to_string(),
                            })?;
                        observed_event_lock =
                            matches!(ev_probe.try_lock_shared(), Err(fs::TryLockError::WouldBlock));
                        let ctx_probe = fs::OpenOptions::new()
                            .read(true)
                            .append(true)
                            .open(canonical_dir.join("contexts.jsonl"))
                            .map_err(|err| AppError::Io {
                                operation: "probe context log lock",
                                detail: err.to_string(),
                            })?;
                        observed_context_lock = matches!(
                            ctx_probe.try_lock_shared(),
                            Err(fs::TryLockError::WouldBlock)
                        );
                        Ok(())
                    },
                )
                .ok()?;
            assert!(observed_event_lock);
            assert!(observed_context_lock);
            drop((ev_store, ctx_log));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn refused_resume_on_locked_context_log_preserves_torn_event_log_bytes() {
        use std::io::Write as _;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("locked-resume-no-trunc").ok()?;
            let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
            let state_dir = tmp.state_dir("state")?;
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout(agy_ok("a-done"));
            let mut part1 = base_options(plan_path);
            part1.state_dir = Some(state_dir.clone());
            part1.max_ticks = MaxTicks::const_new::<4>();
            assert_eq!(
                execute_plan_with_spawner(
                    &part1,
                    ThreadedProcessSpawner::new(fake),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<4>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );

            // Append a torn trailing line to event_log.jsonl and hold an exclusive lock on contexts.jsonl.
            let state_path = Path::new(state_dir.as_str());
            let mut ev_file = fs::OpenOptions::new()
                .append(true)
                .open(state_path.join("event_log.jsonl"))
                .ok()?;
            ev_file.write_all(b"{\"kind\":\"accepted\",\"torn_tail").ok()?;
            drop(ev_file);
            let before = snapshot_dir_contents(state_path)?;

            let ctx_lock = fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(state_path.join("contexts.jsonl"))
                .ok()?;
            ctx_lock.try_lock().ok()?;

            let mut resume_opts = part1;
            resume_opts.resume = ResumeMode::Resume;
            resume_opts.max_ticks = MaxTicks::const_new::<32>();
            let res = execute_plan_with_spawner(
                &resume_opts,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            );
            assert!(matches!(
                res,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::LockHeld
                )))
            ));
            drop(ctx_lock.unlock());
            drop(ctx_lock);
            assert_eq!(snapshot_dir_contents(state_path)?, before);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn make_oversized_gate_worker(
        opts: &RunPlanOptions,
        base_dir: &symbiote_adapter_cli::WorkingDir,
        router: &symbiote_adapter_cli::CapabilityTaskRouter,
    ) -> super::super::gate_worker::PlanGateWorkerPort<
        ThreadedProcessSpawner<FakeProcessRunner>,
        Arc<symbiote_runtime::ManualClock>,
        symbiote_runtime::OsTempIdPort,
    > {
        let mut cfg = super::super::build_cli_provider_config(
            opts.provider.to_cli_provider_kind(),
            opts.model.clone(),
            opts.worker_mode,
            &crate::cli::CliEnvPassthrough::empty(),
        );
        cfg.working_dir = Some(base_dir.clone());
        let clock = Arc::new(symbiote_runtime::ManualClock::new());
        let shared = super::super::gate_worker::SharedSpawner::new(ThreadedProcessSpawner::new(
            FakeProcessRunner::new(),
        ));
        let spawner = super::super::PinnedWorktreeSpawner::new(shared.clone(), Arc::clone(&clock));
        let cli_worker = super::super::ConcurrentCliWorkerPort::with_clock(
            cfg,
            spawner,
            Arc::clone(&clock),
            Vec::new(),
        )
        .with_task_router(router.clone())
        .into_ordered();
        super::super::gate_worker::PlanGateWorkerPort::new(
            cli_worker,
            super::super::PinnedWorktreeSpawner::new(shared, Arc::clone(&clock)),
            clock,
            super::super::gate_worker::GateRouteTable::new(),
        )
    }

    #[test]
    fn oversized_escaped_plan_bindings_fail_closed_before_creating_session_logs() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("oversized-escaped-bindings").ok()?;
            let small_plan = tmp.write_plan(
                "small.yaml",
                "tasks:\n- id: T-1\n  title: Small\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&small_plan, PlanFilterMode::Runnable).ok()?;
            let (router, steps, base_dir) = super::super::build_plan_router_with_base(
                &small_plan,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;

            let empty_dir = tmp.path.join("empty-state");
            fs::create_dir(&empty_dir).ok()?;
            let empty_state = tmp.state_dir("empty-state")?;
            let mut oversized_opts = base_options(small_plan.clone());
            oversized_opts.state_dir = Some(empty_state.clone());
            let mut oversized_bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &oversized_opts,
                oversized_opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let raw_desc = "\u{0001}".repeat(super::super::MAX_PLAN_BINDINGS_BYTES / 6 + 1024);
            assert!(raw_desc.len() < super::super::MAX_PLAN_BINDINGS_BYTES);
            oversized_bindings.bindings[0].description = Some(raw_desc);
            assert!(
                serde_json::to_vec(&oversized_bindings).ok()?.len()
                    > super::super::MAX_PLAN_BINDINGS_BYTES
            );

            let make_worker = || make_oversized_gate_worker(&oversized_opts, &base_dir, &router);
            let params = super::super::PlanLoopParams {
                options: &oversized_opts,
                compiled: &compiled,
                steps: &[],
                effective_capacity: oversized_opts.capacity.resolve_fresh(),
                max_ticks: oversized_opts.max_ticks,
                poll_ms: oversized_opts.poll_ms,
                max_blocked_polls: oversized_opts.max_blocked_polls,
            };

            // 1. Existing empty state directory stays empty and reusable after refusal.
            let interrupt = core::sync::atomic::AtomicBool::new(false);
            let run_oversized = |target: &StateDirPath| {
                let temp_id = symbiote_runtime::OsTempIdPort::new();
                let mut warnings = Vec::new();
                super::super::execute_fresh_persistent(
                    target,
                    &oversized_bindings,
                    &params,
                    make_worker(),
                    &temp_id,
                    &interrupt,
                    &mut |_, duration| std::thread::sleep(duration),
                    &mut |_| {},
                    &mut warnings,
                )
            };
            assert!(matches!(
                run_oversized(&empty_state),
                Err(AppError::InvalidConfig { field: "plan_bindings", ref detail })
                    if detail.contains("exceed maximum")
            ));
            assert_eq!(snapshot_dir_contents(&empty_dir)?, std::collections::BTreeMap::new());

            // 2. Non-existent state directory is never created on refusal.
            let missing_dir = tmp.path.join("never-created");
            let missing_state = tmp.state_dir("never-created")?;
            assert!(matches!(
                run_oversized(&missing_state),
                Err(AppError::InvalidConfig { field: "plan_bindings", .. })
            ));
            assert!(!missing_dir.exists());

            // 3. Corrected fresh run immediately reuses empty_state cleanly!
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout(agy_ok("done"));
            let mut good_opts = base_options(small_plan);
            good_opts.state_dir = Some(empty_state);
            let out = execute_plan_with_spawner(
                &good_opts,
                ThreadedProcessSpawner::new(fake),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(out, PlanExecutionOutput::Executed(_)));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fresh_startup_rejects_parent_traversal_and_guard_revalidates_dir_emptiness() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("fresh-traversal-and-guard").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let existing_dir = tmp.path.join("existing");
            fs::create_dir(&existing_dir).ok()?;
            let sentinel = br#"{"sentinel":"do-not-overwrite"}"#;
            let sentinel_path = existing_dir.join("plan_bindings.json");
            fs::write(&sentinel_path, sentinel).ok()?;
            let before_existing = snapshot_dir_contents(&existing_dir)?;

            // 1. Fresh run with `--state-dir D/missing/..` fails closed and leaves
            //    `D/plan_bindings.json` byte-for-byte intact with zero stray dirs or logs.
            let sneaky_str = existing_dir.join("missing").join("..").to_str()?.to_owned();
            let sneaky_state = StateDirPath::try_new(sneaky_str).ok()?;
            let mut opts = base_options(plan_path.clone());
            opts.state_dir = Some(sneaky_state.clone());
            assert!(matches!(
                execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("traverses parent")
            ));
            assert_eq!(fs::read(&sentinel_path).ok().as_deref(), Some(&sentinel[..]));
            assert_eq!(snapshot_dir_contents(&existing_dir)?, before_existing);
            assert!(!existing_dir.join("missing").exists());

            // 1b. Fresh run with `--state-dir D/existing_file/..` also fails closed cleanly.
            let file_traversal_str = sentinel_path.join("..").to_str()?.to_owned();
            let file_traversal_state = StateDirPath::try_new(file_traversal_str).ok()?;
            let mut file_traversal_opts = base_options(plan_path.clone());
            file_traversal_opts.state_dir = Some(file_traversal_state);
            assert!(matches!(
                execute_plan_with_spawner(
                    &file_traversal_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("traverses parent")
            ));
            assert_eq!(snapshot_dir_contents(&existing_dir)?, before_existing);

            // 2. Even after `create_dir_all` resolves `D/missing/..` (or another process
            //    populates `D` after prevalidation), the fresh-start guard inside
            //    `open_session_logs_with_guard` canonicalizes and revalidates emptiness
            //    before creating logs or writing bindings.
            let persistence =
                symbiote_runtime::SessionPersistence::open(sneaky_state.as_str()).ok()?;
            let init_ctx = symbiote_context::Context::try_new(vec!["init".to_owned()]).ok()?;
            let guard_res = persistence
                    .open_session_logs_with_commit::<String, super::super::LockedOpenError, _, _, _, ()>(
                        |canonical_dir, snapshot, contexts| {
                            super::super::validate_fresh_state_under_guard(
                                &sneaky_state,
                                canonical_dir,
                                snapshot,
                                contexts,
                                &init_ctx,
                            )?;
                            Ok(())
                        },
                        |_, _| Ok(()),
                        |()| Ok(()),
                    );
            assert!(matches!(
                guard_res.err().map(|e| e.0),
                Some(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("not empty")
            ));
            assert_eq!(fs::read(&sentinel_path).ok().as_deref(), Some(&sentinel[..]));
            assert!(!existing_dir.join("event_log.jsonl").exists());
            assert!(!existing_dir.join("contexts.jsonl").exists());

            // 3. `save_plan_bindings` never overwrites an existing `plan_bindings.json`.
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            assert!(matches!(
                super::super::save_plan_bindings(&existing_dir, &bindings),
                Err(AppError::Io { operation: "atomically publish plan bindings file", .. })
            ));
            assert_eq!(fs::read(&sentinel_path).ok().as_deref(), Some(&sentinel[..]));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_state_dir_redirect_mid_init_never_splits_logs_and_bindings() {
        use std::os::unix::fs::symlink;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("symlink-no-split").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let init_ctx = super::super::initial_plan_context(&opts).ok()?;

            let dir_a = tmp.path.join("dir-a");
            let dir_b = tmp.path.join("dir-b");
            let link = tmp.path.join("current");
            fs::create_dir(&dir_a).ok()?;
            fs::create_dir(&dir_b).ok()?;
            symlink(&dir_a, &link).ok()?;
            let link_state = StateDirPath::try_new(link.to_str()?.to_owned()).ok()?;

            let (store, ctx_log, _) =
                super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                    &link_state,
                    &encoded,
                    &init_ctx,
                    |_| {
                        fs::remove_file(&link).and_then(|()| symlink(&dir_b, &link)).map_err(
                            |err| AppError::Io {
                                operation: "redirect test symlink",
                                detail: err.to_string(),
                            },
                        )
                    },
                    |_| Ok(()),
                )
                .ok()?;

            let canonical_a = fs::canonicalize(&dir_a).ok()?;
            assert_eq!(store.dir(), canonical_a);
            assert_eq!(ctx_log.dir(), canonical_a);
            assert!(dir_a.join("event_log.jsonl").is_file());
            assert!(dir_a.join("contexts.jsonl").is_file());
            assert!(dir_a.join("plan_bindings.json").is_file());
            assert!(!dir_b.join("event_log.jsonl").exists());
            assert!(!dir_b.join("contexts.jsonl").exists());
            assert!(!dir_b.join("plan_bindings.json").exists());
            drop((store, ctx_log));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn failed_binding_publication_rolls_back_empty_logs_so_fresh_startup_recovers() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-fail-rollback-logs").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let init_ctx = super::super::initial_plan_context(&opts).ok()?;

            // 1. Competing plan_bindings.json injected before hard_link fails publication and
            //    rolls back BOTH newly created empty logs while holding their exclusive locks.
            let competed_dir = tmp.path.join("competed-state");
            fs::create_dir(&competed_dir).ok()?;
            let competed_state = tmp.state_dir("competed-state")?;
            let sentinel = br#"{"competing":true}"#;
            let res_competed = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &competed_state,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |canonical_dir| {
                    fs::write(canonical_dir.join("plan_bindings.json"), sentinel).map_err(|err| {
                        AppError::Io {
                            operation: "inject competing bindings",
                            detail: err.to_string(),
                        }
                    })
                },
            );
            assert!(matches!(
                res_competed,
                Err(AppError::Io { operation: "atomically publish plan bindings file", .. })
            ));
            assert!(!competed_dir.join("event_log.jsonl").exists());
            assert!(!competed_dir.join("contexts.jsonl").exists());
            assert_eq!(
                fs::read(competed_dir.join("plan_bindings.json")).ok().as_deref(),
                Some(&sentinel[..])
            );

            // 2. Transient binding publication I/O failure leaves fresh dir completely empty
            //    so a subsequent fresh execute_plan_with_spawner succeeds cleanly.
            let fresh_dir = tmp.path.join("recoverable-state");
            fs::create_dir(&fresh_dir).ok()?;
            let fresh_state = tmp.state_dir("recoverable-state")?;
            let res_io = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &fresh_state,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |_| {
                    Err(AppError::Io {
                        operation: "write temporary plan bindings file",
                        detail: "simulated transient disk full".to_owned(),
                    })
                },
            );
            assert!(matches!(
                res_io,
                Err(AppError::Io { operation: "write temporary plan bindings file", .. })
            ));
            assert_eq!(snapshot_dir_contents(&fresh_dir)?, std::collections::BTreeMap::new());

            // Verify Display on LockedOpenError is exercised cleanly.
            let wrapped = super::super::LockedOpenError::from(AppError::Io {
                operation: "display check",
                detail: "ok".to_owned(),
            });
            assert_ne!(wrapped.to_string(), "");

            let mut fake = FakeProcessRunner::new();
            fake.push_stdout(agy_ok("recovered"));
            let mut run_opts = base_options(plan_path);
            run_opts.state_dir = Some(fresh_state);
            let out = execute_plan_with_spawner(
                &run_opts,
                ThreadedProcessSpawner::new(fake),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(out, PlanExecutionOutput::Executed(_)));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn directory_replacement_before_commit_never_splits_or_deletes_other_session() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("dir-replace-before-commit").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let init_ctx = super::super::initial_plan_context(&opts).ok()?;

            // 1. Pass 47 exact reproduction (populated replacement): rename state -> old,
            //    move populated session into state, let bindings commit run. Replacement
            //    session's logs AND bindings MUST stay 100% byte-for-byte intact!
            let state = tmp.path.join("state");
            let old = tmp.path.join("old");
            let other = tmp.path.join("other");
            fs::create_dir(&state).ok()?;
            fs::create_dir(&other).ok()?;
            let other_ev = b"{\"kind\":\"other-event\"}\n";
            let other_ctx = b"{\"kind\":\"other-context\"}\n";
            let other_bindings = br#"{"other":true}"#;
            fs::write(other.join("event_log.jsonl"), other_ev).ok()?;
            fs::write(other.join("contexts.jsonl"), other_ctx).ok()?;
            fs::write(other.join("plan_bindings.json"), other_bindings).ok()?;

            let state_dir = tmp.state_dir("state")?;
            let res_pop = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &state_dir,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |canonical_dir| {
                    fs::rename(canonical_dir, &old)
                        .and_then(|()| fs::rename(&other, canonical_dir))
                        .map_err(|err| AppError::Io {
                            operation: "swap test session dir",
                            detail: err.to_string(),
                        })
                },
            );
            assert!(matches!(
                res_pop,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::RollbackFailed {
                        phase: symbiote_runtime::StoreRollbackPhase::DirectoryIdentityCheck,
                        ..
                    }
                )))
            ));
            assert_eq!(
                fs::read(state.join("event_log.jsonl")).ok().as_deref(),
                Some(&other_ev[..])
            );
            assert_eq!(
                fs::read(state.join("contexts.jsonl")).ok().as_deref(),
                Some(&other_ctx[..])
            );
            assert_eq!(
                fs::read(state.join("plan_bindings.json")).ok().as_deref(),
                Some(&other_bindings[..])
            );
            assert!(old.join("event_log.jsonl").is_file());

            // 2. Pass 47 second case (empty replacement): rename state -> old, move empty
            //    dir into state, let bindings commit run -> fails closed with zero split files!
            let state2 = tmp.path.join("state2");
            let old2 = tmp.path.join("old2");
            let empty2 = tmp.path.join("empty2");
            fs::create_dir(&state2).ok()?;
            fs::create_dir(&empty2).ok()?;
            let state_dir2 = tmp.state_dir("state2")?;
            let res_empty = super::super::open_fresh_persistent_logs_and_bindings_with_hooks(
                &state_dir2,
                &encoded,
                &init_ctx,
                |_| Ok(()),
                |canonical_dir| {
                    fs::rename(canonical_dir, &old2)
                        .and_then(|()| fs::rename(&empty2, canonical_dir))
                        .map_err(|err| AppError::Io {
                            operation: "swap empty test session dir",
                            detail: err.to_string(),
                        })
                },
            );
            assert!(res_empty.is_err());
            assert_eq!(snapshot_dir_contents(&state2)?, std::collections::BTreeMap::new());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn fresh_startup_verifies_logs_before_bindings_and_rolls_back_bindings_on_drift() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-tx-rollback").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let init_ctx = super::super::initial_plan_context(&opts).ok()?;

            // 1. Pass 54 P1 #2a: removing event_log.jsonl in before_commit while keeping
            //    the directory intact MUST fail closed BEFORE publishing plan_bindings.json
            //    (zero bindings sync calls) and roll back contexts.jsonl so zero orphan
            //    plan_bindings.json remains!
            let state3 = tmp.path.join("state3-remove-ev");
            fs::create_dir(&state3).ok()?;
            let state_dir3 = tmp.state_dir("state3-remove-ev")?;
            let mut pre_publish_sync_calls = 0usize;
            let res_rm_ev = super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                &state_dir3,
                &encoded,
                &init_ctx,
                || {},
                |_| Ok(()),
                |canonical_dir| {
                    fs::remove_file(canonical_dir.join("event_log.jsonl")).map_err(|err| {
                        AppError::Io {
                            operation: "remove event log before commit",
                            detail: err.to_string(),
                        }
                    })
                },
                |anchor, dir| {
                    pre_publish_sync_calls += 1;
                    anchor.sync_all(dir)
                },
            );
            assert_eq!(pre_publish_sync_calls, 0);
            assert!(matches!(
                res_rm_ev,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::IdentityLost(
                        symbiote_runtime::StoreIdentityTarget::LogFile
                    )
                )))
            ));
            assert_eq!(snapshot_dir_contents(&state3)?, std::collections::BTreeMap::new());

            // 2. Pass 54 P1 #2 + P2 #6: if BOTH logs disappear during bindings dir sync
            //    (after plan_bindings.json is already published), final verification fails,
            //    PublishedPlanBindings::rollback_with removes plan_bindings.json AND
            //    independently fsyncs the directory even when pair rollback unlinks nothing!
            let state4 = tmp.path.join("state4-post-publish-rb");
            fs::create_dir(&state4).ok()?;
            let state_dir4 = tmp.state_dir("state4-post-publish-rb")?;
            let mut bindings_sync_calls = 0usize;
            let res_post_rb = super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                &state_dir4,
                &encoded,
                &init_ctx,
                || {},
                |_| Ok(()),
                |_| Ok(()),
                |anchor, dir| {
                    bindings_sync_calls += 1;
                    anchor.sync_all(dir)?;
                    if bindings_sync_calls == 1 {
                        fs::remove_file(dir.join("event_log.jsonl"))
                            .and_then(|()| fs::remove_file(dir.join("contexts.jsonl")))
                            .map_err(|err| AppError::Io {
                                operation: "remove both logs during bindings sync",
                                detail: err.to_string(),
                            })?;
                    }
                    Ok(())
                },
            );
            assert_eq!(bindings_sync_calls, 2);
            assert!(matches!(
                res_post_rb,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::IdentityLost(
                        symbiote_runtime::StoreIdentityTarget::LogFile
                    )
                )))
            ));
            assert_eq!(snapshot_dir_contents(&state4)?, std::collections::BTreeMap::new());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn fresh_startup_surfaces_bindings_rollback_sync_error_on_post_publish_drift() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-tx-rollback-sync-err").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let init_ctx = super::super::initial_plan_context(&opts).ok()?;

            let state5 = tmp.path.join("state5-post-publish-rb-sync-err");
            fs::create_dir(&state5).ok()?;
            let state_dir5 = tmp.state_dir("state5-post-publish-rb-sync-err")?;
            let mut sync_calls5 = 0usize;
            let res_post_rb_err =
                super::super::open_fresh_persistent_logs_and_bindings_with_sync_hook(
                    &state_dir5,
                    &encoded,
                    &init_ctx,
                    || {},
                    |_| Ok(()),
                    |_| Ok(()),
                    |anchor, dir| {
                        sync_calls5 += 1;
                        if sync_calls5 == 1 {
                            anchor.sync_all(dir)?;
                            fs::remove_file(dir.join("event_log.jsonl")).map_err(|err| {
                                AppError::Io {
                                    operation: "remove event log during bindings sync",
                                    detail: err.to_string(),
                                }
                            })
                        } else {
                            Err(AppError::Io {
                                operation: "sync plan bindings directory",
                                detail: "bindings rollback sync fail".to_owned(),
                            })
                        }
                    },
                );
            assert_eq!(sync_calls5, 2);
            assert!(matches!(
                res_post_rb_err,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::RollbackFailed {
                        primary: Some(symbiote_runtime::StoreErrorKind::IdentityLost),
                        phase: symbiote_runtime::StoreRollbackPhase::CommitRollback,
                    }
                )))
            ));
            assert_eq!(snapshot_dir_contents(&state5)?, std::collections::BTreeMap::new());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn save_plan_bindings_preserves_replaced_target_on_publish_and_rollback() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-identity-rollback").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let replacement = br#"{"owner":"replacement"}"#;

            // 1. Swapping tmp_path in before_publish fails closed without publishing or
            //    deleting the replacement file.
            let dir1 = tmp.path.join("swap-tmp");
            fs::create_dir(&dir1).ok()?;
            let anchor1 = super::super::PlanDirAnchor::open(&dir1).ok()?;
            let mut captured_tmp: Option<PathBuf> = None;
            let res1 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                &dir1,
                &anchor1,
                &encoded,
                |tmp_path| {
                    captured_tmp = Some(tmp_path.to_path_buf());
                    drop(fs::remove_file(tmp_path));
                    drop(fs::write(tmp_path, replacement));
                },
                super::super::PlanBindingsSaveOps {
                    write_and_sync: super::super::write_and_sync_plan_file,
                    sync_dir: super::super::PlanDirAnchor::sync_all,
                    remove: super::super::remove_plan_path,
                },
            );
            assert!(matches!(
                res1,
                Err(AppError::Io { operation: "atomically publish plan bindings file", ref detail })
                    if detail.contains("unlinked or replaced")
            ));
            assert!(!dir1.join("plan_bindings.json").exists());
            let replaced_tmp = captured_tmp?;
            assert_eq!(fs::read(&replaced_tmp).ok().as_deref(), Some(&replacement[..]));

            // 2. Post-link replacement during tmp unlink fails closed without unlinking target.
            let dir2 = tmp.path.join("swap-post-link");
            fs::create_dir(&dir2).ok()?;
            let anchor2 = super::super::PlanDirAnchor::open(&dir2).ok()?;
            let target2 = dir2.join("plan_bindings.json");
            let res2 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                &dir2,
                &anchor2,
                &encoded,
                |_| {},
                super::super::PlanBindingsSaveOps {
                    write_and_sync: super::super::write_and_sync_plan_file,
                    sync_dir: super::super::PlanDirAnchor::sync_all,
                    remove: |p: &Path| {
                        fs::remove_file(p)?;
                        fs::remove_file(&target2)?;
                        fs::write(&target2, replacement)
                    },
                },
            );
            assert!(matches!(
                res2,
                Err(AppError::Io { operation: "verify published plan bindings file", ref detail })
                    if detail.contains("unlinked or replaced")
            ));
            assert_eq!(fs::read(&target2).ok().as_deref(), Some(&replacement[..]));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn save_plan_bindings_rejects_target_replaced_during_dir_sync() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-swap-during-sync").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let replacement = br#"{"owner":"replacement"}"#;
            let dir3 = tmp.path.join("swap-during-sync");
            fs::create_dir(&dir3).ok()?;
            let anchor3 = super::super::PlanDirAnchor::open(&dir3).ok()?;
            let target3 = dir3.join("plan_bindings.json");
            let res3 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                &dir3,
                &anchor3,
                &encoded,
                |_| {},
                super::super::PlanBindingsSaveOps {
                    write_and_sync: super::super::write_and_sync_plan_file,
                    sync_dir: |anchor: &super::super::PlanDirAnchor, d: &Path| {
                        anchor.sync_all(d)?;
                        fs::remove_file(&target3)
                            .and_then(|()| fs::write(&target3, replacement))
                            .map_err(|err| AppError::Io {
                                operation: "swap target during sync",
                                detail: err.to_string(),
                            })
                    },
                    remove: super::super::remove_plan_path,
                },
            );
            assert!(matches!(
                res3,
                Err(AppError::Io { operation: "verify published plan bindings file", ref detail })
                    if detail.contains("unlinked or replaced")
            ));
            assert_eq!(fs::read(&target3).ok().as_deref(), Some(&replacement[..]));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn save_plan_bindings_rollback_refuses_to_unlink_replaced_target() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-rollback-owner").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let replacement = br#"{"owner":"replacement"}"#;

            // 1. Replacing target before sync_dir fails -> rollback refuses to unlink replacement.
            let dir3 = tmp.path.join("swap-sync-rb");
            fs::create_dir(&dir3).ok()?;
            let anchor3 = super::super::PlanDirAnchor::open(&dir3).ok()?;
            let target3 = dir3.join("plan_bindings.json");
            let res3 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                &dir3,
                &anchor3,
                &encoded,
                |_| {},
                super::super::PlanBindingsSaveOps {
                    write_and_sync: super::super::write_and_sync_plan_file,
                    sync_dir: |_: &super::super::PlanDirAnchor, _: &Path| {
                        drop(fs::remove_file(&target3));
                        drop(fs::write(&target3, replacement));
                        Err(AppError::Io {
                            operation: "sync plan bindings directory",
                            detail: "sync failed".to_owned(),
                        })
                    },
                    remove: super::super::remove_plan_path,
                },
            );
            assert!(matches!(
                res3,
                Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                    if detail.contains("refused to unlink replaced")
            ));
            assert_eq!(fs::read(&target3).ok().as_deref(), Some(&replacement[..]));

            // 2. Replacing target when tmp unlink fails -> rollback refuses to unlink replacement.
            let dir4 = tmp.path.join("swap-unlink-rb");
            fs::create_dir(&dir4).ok()?;
            let anchor4 = super::super::PlanDirAnchor::open(&dir4).ok()?;
            let target4 = dir4.join("plan_bindings.json");
            let res4 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                &dir4,
                &anchor4,
                &encoded,
                |_| {},
                super::super::PlanBindingsSaveOps {
                    write_and_sync: super::super::write_and_sync_plan_file,
                    sync_dir: super::super::PlanDirAnchor::sync_all,
                    remove: |_: &Path| {
                        drop(fs::remove_file(&target4));
                        drop(fs::write(&target4, replacement));
                        Err(io::Error::other("tmp unlink failed"))
                    },
                },
            );
            assert!(matches!(
                res4,
                Err(AppError::Io { operation: "remove temporary plan bindings file", ref detail })
                    if detail.contains("refused to unlink replaced")
            ));
            assert_eq!(fs::read(&target4).ok().as_deref(), Some(&replacement[..]));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn rollback_owned_plan_file_skips_dir_sync_when_target_already_missing() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-rollback-already-missing").ok()?;
            let anchor = super::super::PlanDirAnchor::open(&tmp.path).ok()?;
            let target = tmp.path.join("plan_bindings.json");
            let file = fs::File::create(&target).ok()?;
            let identity =
                super::super::PlanFileIdentity::from_file_with(&file, &target, fs::File::metadata)
                    .ok()?;
            drop(file);
            fs::remove_file(&target).ok()?;
            let mut sync_calls = 0usize;
            let res = super::super::rollback_owned_plan_file_with_sync(
                &anchor,
                &tmp.path,
                identity,
                &target,
                &mut super::super::remove_plan_path,
                &mut |_: &super::super::PlanDirAnchor, _: &Path| {
                    sync_calls += 1;
                    Ok(())
                },
            );
            assert_eq!(res, Ok(()));
            assert_eq!(sync_calls, 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn save_plan_bindings_preserves_replaced_symlink_and_write_fail_dir_swap() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("bindings-symlink-write-swap").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;
            let replacement = br#"{"owner":"replacement"}"#;

            // 1. Pass 54 P1 #4: replacing plan_bindings.json with a symlink pointing to the
            //    renamed original inode MUST fail identity check and preserve the symlink!
            let dir5 = tmp.path.join("swap-symlink-rb");
            fs::create_dir(&dir5).ok()?;
            let anchor5 = super::super::PlanDirAnchor::open(&dir5).ok()?;
            let target5 = dir5.join("plan_bindings.json");
            let moved5 = dir5.join("plan_bindings.orig");
            let res5 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                &dir5,
                &anchor5,
                &encoded,
                |_| {},
                super::super::PlanBindingsSaveOps {
                    write_and_sync: super::super::write_and_sync_plan_file,
                    sync_dir: |_: &super::super::PlanDirAnchor, _: &Path| {
                        drop(fs::rename(&target5, &moved5));
                        drop(std::os::unix::fs::symlink(&moved5, &target5));
                        Err(AppError::Io {
                            operation: "sync plan bindings directory",
                            detail: "sync failed after symlink swap".to_owned(),
                        })
                    },
                    remove: super::super::remove_plan_path,
                },
            );
            assert!(matches!(
                res5,
                Err(AppError::Io { operation: "sync plan bindings directory", ref detail })
                    if detail.contains("refused to unlink replaced")
            ));
            assert!(fs::symlink_metadata(&target5).ok()?.file_type().is_symlink());
            assert!(moved5.is_file());

            // 2. Pass 54 P1 #3: replacing the directory during write_and_sync failure MUST
            //    preserve the replacement directory's temp file untouched!
            let dir6 = tmp.path.join("write-fail-dir-swap");
            let old6 = tmp.path.join("write-fail-dir-old");
            let other6 = tmp.path.join("write-fail-dir-other");
            fs::create_dir(&dir6).ok()?;
            fs::create_dir(&other6).ok()?;
            let anchor6 = super::super::PlanDirAnchor::open(&dir6).ok()?;
            let mut replaced_tmp_name6: Option<std::ffi::OsString> = None;
            let res6 = super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                &dir6,
                &anchor6,
                &encoded,
                |_| {},
                super::super::PlanBindingsSaveOps {
                    write_and_sync: |_: &mut fs::File, _: &[u8]| {
                        if let Ok(entries) = fs::read_dir(&dir6) {
                            for entry in entries.flatten() {
                                let name = entry.file_name();
                                replaced_tmp_name6 = Some(name.clone());
                                drop(fs::write(other6.join(&name), replacement));
                            }
                        }
                        drop(fs::rename(&dir6, &old6));
                        drop(fs::rename(&other6, &dir6));
                        Err(io::Error::other("write failed mid-swap"))
                    },
                    sync_dir: super::super::PlanDirAnchor::sync_all,
                    remove: super::super::remove_plan_path,
                },
            );
            assert!(matches!(
                res6,
                Err(AppError::Io { operation: "write temporary plan bindings file", ref detail })
                    if detail.contains("write failed mid-swap")
                        && detail.contains("removed or replaced")
            ));
            let tmp_name6 = replaced_tmp_name6?;
            assert_eq!(fs::read(dir6.join(&tmp_name6)).ok().as_deref(), Some(&replacement[..]));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn covers_plan_dir_anchor_and_identity_helper_error_paths() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-anchor-helpers").ok()?;
            let dir = tmp.path.join("state");
            fs::create_dir(&dir).ok()?;
            let meta_ok = fs::metadata(&dir).ok()?;
            assert_eq!(
                super::super::plan_path_identity_check((0, 0), Ok(meta_ok), &dir, "op"),
                Ok(super::super::PlanPathIdentityCheck::Mismatch)
            );
            assert_eq!(
                super::super::plan_path_identity_check(
                    (0, 0),
                    Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                    &dir,
                    "op",
                ),
                Ok(super::super::PlanPathIdentityCheck::Missing)
            );
            assert!(matches!(
                super::super::plan_path_identity_check(
                    (0, 0),
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                    &dir,
                    "op",
                ),
                Err(AppError::Io { operation: "op", .. })
            ));
            assert!(super::super::PlanDirAnchor::open(&tmp.path.join("missing")).is_err());
            assert!(
                super::super::PlanDirAnchor::open_with(
                    &dir,
                    |p| fs::File::open(p),
                    |_| { Err(io::Error::other("meta err")) }
                )
                .is_err()
            );
            let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
            let mut rm = super::super::remove_plan_path;
            assert!(
                super::super::create_temp_plan_bindings_file_with(
                    &anchor,
                    &dir,
                    &dir.join("missing/f.tmp"),
                    |p| fs::OpenOptions::new().create_new(true).write(true).open(p),
                    fs::File::metadata,
                    &mut rm,
                )
                .is_err()
            );
            // 1. Transient first metadata error: retry verifies descriptor identity and cleans up.
            let tmp_meta_path = dir.join("f.tmp");
            let mut meta_calls = 0usize;
            assert!(matches!(
                super::super::create_temp_plan_bindings_file_with(
                    &anchor,
                    &dir,
                    &tmp_meta_path,
                    |p| fs::OpenOptions::new().create_new(true).write(true).open(p),
                    |file| {
                        meta_calls += 1;
                        if meta_calls == 1 {
                            Err(io::Error::other("tmp meta err"))
                        } else {
                            file.metadata()
                        }
                    },
                    &mut rm,
                ),
                Err(AppError::Io { operation: "inspect temporary plan bindings file", ref detail })
                    if detail.contains("tmp meta err")
            ));
            assert_eq!(meta_calls, 2);
            // Zero leftover .tmp file after verified cleanup!
            assert!(!tmp_meta_path.exists());
            let state_dir = tmp.state_dir("state")?;
            let temp_id = symbiote_runtime::OsTempIdPort::new();
            assert!(
                super::super::open_session_persistence_and_anchor_with_dyn(
                    &state_dir,
                    &temp_id,
                    &mut |_| Err(AppError::Io { operation: "anchor", detail: "fail".to_owned() }),
                )
                .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn create_temp_plan_bindings_file_refuses_unknown_or_replaced_cleanup() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-temp-cleanup-ownership").ok()?;
            let dir = tmp.path.join("state");
            fs::create_dir(&dir).ok()?;
            let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;

            // 1. Persistent metadata error: ownership stays unknown, so removal is refused.
            let tmp_unknown_path = dir.join("f-unknown.tmp");
            let mut remove_calls = 0usize;
            assert!(matches!(
                super::super::create_temp_plan_bindings_file_with(
                    &anchor,
                    &dir,
                    &tmp_unknown_path,
                    |p| fs::OpenOptions::new().create_new(true).write(true).open(p),
                    |_| Err(io::Error::other("persistent meta err")),
                    &mut |p| {
                        remove_calls += 1;
                        fs::remove_file(p)
                    },
                ),
                Err(AppError::Io { operation: "inspect temporary plan bindings file", ref detail })
                    if detail.contains("persistent meta err")
                        && detail.contains("refused to remove")
            ));
            assert_eq!(remove_calls, 0);
            assert!(tmp_unknown_path.is_file());
            fs::remove_file(&tmp_unknown_path).ok()?;

            // 2. Transient metadata error where tmp_path was replaced by another regular file:
            //    retry recovers original fd identity, detects inode mismatch, preserves replacement.
            let tmp_replaced_path = dir.join("f-replaced.tmp");
            let replacement_bytes = b"foreign-temp-file";
            let mut replace_meta_calls = 0usize;
            let mut replace_remove_calls = 0usize;
            assert!(matches!(
                super::super::create_temp_plan_bindings_file_with(
                    &anchor,
                    &dir,
                    &tmp_replaced_path,
                    |p| fs::OpenOptions::new().create_new(true).write(true).open(p),
                    |file| {
                        replace_meta_calls += 1;
                        if replace_meta_calls == 1 {
                            drop(fs::remove_file(&tmp_replaced_path));
                            drop(fs::write(&tmp_replaced_path, replacement_bytes));
                            Err(io::Error::other("raced meta err"))
                        } else {
                            file.metadata()
                        }
                    },
                    &mut |p| {
                        replace_remove_calls += 1;
                        fs::remove_file(p)
                    },
                ),
                Err(AppError::Io { operation: "inspect temporary plan bindings file", ref detail })
                    if detail.contains("raced meta err")
                        && detail.contains("refused to unlink replaced")
            ));
            assert_eq!(replace_meta_calls, 2);
            assert_eq!(replace_remove_calls, 0);
            assert_eq!(fs::read(&tmp_replaced_path).ok().as_deref(), Some(&replacement_bytes[..]));
            fs::remove_file(&tmp_replaced_path).ok()?;
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn plan_dir_anchor_lock_serializes_bindings_publication_and_surfaces_lock_errors() {
        use std::sync::mpsc;
        use std::time::Duration;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-dir-lock-serializes").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );

            // 1. Holding exclusive OS lock on state directory blocks bindings publication until
            //    released, proving directory-entry serialization across handles.
            let dir = tmp.path.join("state");
            fs::create_dir(&dir).ok()?;
            let holder = fs::File::open(&dir).ok()?;
            holder.lock().ok()?;
            let thread_dir = dir.clone();
            let thread_bindings = bindings.clone();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let res = super::super::PlanDirAnchor::open(&thread_dir).and_then(|anchor| {
                    let encoded_inner =
                        super::super::SerializedPlanBindings::try_encode(&thread_bindings)?;
                    super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                        &thread_dir,
                        &anchor,
                        &encoded_inner,
                        |_| {
                            let _ = entered_tx.send(());
                        },
                        super::super::PlanBindingsSaveOps {
                            write_and_sync: super::super::write_and_sync_plan_file,
                            sync_dir: super::super::PlanDirAnchor::sync_all,
                            remove: super::super::remove_plan_path,
                        },
                    )
                    .map(|_| ())
                });
                let _ = done_tx.send(res.is_ok());
            });
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            assert_eq!(
                done_rx.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            assert!(!dir.join("plan_bindings.json").exists());
            drop(holder);
            assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(true));
            assert!(handle.join().is_ok());
            assert!(dir.join("plan_bindings.json").is_file());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn plan_dir_anchor_lock_surfaces_save_and_helper_lock_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-dir-lock-err").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let encoded = super::super::SerializedPlanBindings::try_encode(&bindings).ok()?;

            // Cover lock_exclusive error branches across save, rollback, and recovery helpers.
            let err_dir = tmp.path.join("lock-err-state");
            fs::create_dir(&err_dir).ok()?;
            let anchor = super::super::PlanDirAnchor::open(&err_dir).ok()?;

            // Publish lock failure in save_plan_bindings_bytes_with_anchor_and_ops.
            let mut captured_tmp: Option<PathBuf> = None;
            anchor.arm_lock_error();
            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &err_dir,
                    &anchor,
                    &encoded,
                    |tmp_path| {
                        captured_tmp = Some(tmp_path.to_path_buf());
                    },
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: super::super::write_and_sync_plan_file,
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: super::super::remove_plan_path,
                    },
                ),
                Err(AppError::Io { operation: "lock plan state directory", ref detail })
                    if detail.contains("injected plan directory lock failure")
            ));
            if let Some(tmp_path) = captured_tmp {
                drop(fs::remove_file(tmp_path));
            }

            // Write-failure temp cleanup lock failure.
            anchor.arm_lock_error();
            assert!(matches!(
                super::super::save_plan_bindings_bytes_with_anchor_and_ops(
                    &err_dir,
                    &anchor,
                    &encoded,
                    |_| {},
                    super::super::PlanBindingsSaveOps {
                        write_and_sync: |_: &mut fs::File, _: &[u8]| {
                            Err(io::Error::other("write fail"))
                        },
                        sync_dir: super::super::PlanDirAnchor::sync_all,
                        remove: super::super::remove_plan_path,
                    },
                ),
                Err(AppError::Io { operation: "write temporary plan bindings file", ref detail })
                    if detail.contains("write fail")
                        && detail.contains("injected plan directory lock failure")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn plan_dir_anchor_lock_surfaces_helper_lock_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-dir-helper-lock-err").ok()?;
            let err_dir = tmp.path.join("lock-err-state");
            fs::create_dir(&err_dir).ok()?;
            let anchor = super::super::PlanDirAnchor::open(&err_dir).ok()?;
            let mut rm = super::super::remove_plan_path;
            let mut sd = super::super::PlanDirAnchor::sync_all;

            // Helper lock-error branches: cleanup_uninspected, rollback, verify_temp, verify_pub.
            let probe_path = err_dir.join("probe.tmp");
            let (probe_file, probe_id) = super::super::create_temp_plan_bindings_file(
                &anchor,
                &err_dir,
                &probe_path,
                &mut rm,
            )
            .ok()?;
            let primary = AppError::Io {
                operation: "inspect temporary plan bindings file",
                detail: "primary".to_owned(),
            };
            anchor.arm_lock_error();
            assert!(matches!(
                super::super::cleanup_uninspected_temp_plan_file_for_meta(
                    &anchor,
                    &err_dir,
                    &probe_path,
                    Ok(probe_id),
                    fs::symlink_metadata(&probe_path),
                    primary,
                    &mut rm,
                ),
                AppError::Io { ref detail, .. }
                    if detail.contains("primary")
                        && detail.contains("injected plan directory lock failure")
            ));
            anchor.arm_lock_error();
            assert!(matches!(
                super::super::rollback_owned_plan_file_with_sync(
                    &anchor,
                    &err_dir,
                    probe_id,
                    &probe_path,
                    &mut rm,
                    &mut sd,
                ),
                Err(ref msg) if msg.contains("injected plan directory lock failure")
            ));
            anchor.arm_lock_error();
            assert!(matches!(
                super::super::verify_temp_plan_file_with_recovery(
                    &anchor,
                    &err_dir,
                    probe_id,
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &probe_path,
                    "op",
                    &mut rm,
                ),
                Err(AppError::Io { operation: "lock plan state directory", .. })
            ));
            anchor.arm_lock_error();
            assert!(matches!(
                super::super::verify_published_plan_target_with_recovery(
                    &anchor,
                    &err_dir,
                    probe_id,
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &probe_path,
                    "op",
                    &mut rm,
                    &mut sd,
                ),
                Err(AppError::Io { operation: "lock plan state directory", .. })
            ));
            drop(probe_file);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn plan_dir_anchor_post_link_temp_removal_handles_metadata_and_lock_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-post-link-meta-err").ok()?;
            let err_dir = tmp.path.join("state");
            fs::create_dir(&err_dir).ok()?;
            let anchor = super::super::PlanDirAnchor::open(&err_dir).ok()?;
            let mut rm = super::super::remove_plan_path;

            // Post-link temp removal metadata error recovery in plan bindings publisher.
            let post_tmp_path = err_dir.join("post_meta.tmp");
            let (post_file, post_id) = super::super::create_temp_plan_bindings_file(
                &anchor,
                &err_dir,
                &post_tmp_path,
                &mut rm,
            )
            .ok()?;
            assert!(matches!(
                super::super::remove_temp_plan_after_link_with_checks(
                    &anchor,
                    &err_dir,
                    post_id,
                    Err(AppError::Io {
                        operation: "verify plan state directory",
                        detail: "post dir stat err".to_owned(),
                    }),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &post_tmp_path,
                    &mut rm,
                ),
                Err(ref msg) if msg.contains("post dir stat err")
            ));
            assert!(!post_tmp_path.exists());
            drop(post_file);

            let post_fail_path = err_dir.join("post_meta_fail.tmp");
            let (post_fail_file, post_fail_id) = super::super::create_temp_plan_bindings_file(
                &anchor,
                &err_dir,
                &post_fail_path,
                &mut rm,
            )
            .ok()?;
            assert!(matches!(
                super::super::remove_temp_plan_after_link_with_checks(
                    &anchor,
                    &err_dir,
                    post_fail_id,
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    Err(AppError::Io {
                        operation: "verify plan bindings file",
                        detail: "post file stat err".to_owned(),
                    }),
                    &post_fail_path,
                    &mut |_: &Path| Err(io::Error::other("post unlink denied")),
                ),
                Err(ref msg)
                    if msg.contains("post file stat err") && msg.contains("post unlink denied")
            ));
            assert!(post_fail_path.is_file());
            assert!(matches!(
                super::super::remove_temp_plan_after_link_with_checks(
                    &anchor,
                    &err_dir,
                    post_fail_id,
                    Ok(super::super::PlanPathIdentityCheck::Mismatch),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &post_fail_path,
                    &mut rm,
                ),
                Err(ref msg) if msg.contains("refused to unlink")
            ));
            anchor.arm_lock_error();
            assert!(matches!(
                super::super::remove_temp_plan_after_link_with_checks(
                    &anchor,
                    &err_dir,
                    post_fail_id,
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &post_fail_path,
                    &mut rm,
                ),
                Err(ref msg) if msg.contains("injected plan directory lock failure")
            ));
            drop(post_fail_file);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn covers_uninspected_temp_plan_file_cleanup_branches() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-uninspected-tmp-cleanup").ok()?;
            let dir = tmp.path.join("state");
            fs::create_dir(&dir).ok()?;
            let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
            let mut rm = super::super::remove_plan_path;
            let other_dir = tmp.path.join("other-state");
            fs::create_dir(&other_dir).ok()?;
            let primary_meta = AppError::Io {
                operation: "inspect temporary plan bindings file",
                detail: "primary meta fail".to_owned(),
            };
            let retry_err = AppError::Io {
                operation: "inspect temporary plan bindings file",
                detail: "retry meta fail".to_owned(),
            };
            let owned_path = dir.join("owned.tmp");
            let owned_file =
                fs::OpenOptions::new().create_new(true).write(true).open(&owned_path).ok()?;
            let owned_identity = super::super::PlanFileIdentity::from_file_with(
                &owned_file,
                &owned_path,
                fs::File::metadata,
            )
            .ok()?;

            // 1. Unknown descriptor identity refuses removal without invoking remove_fn.
            let mut unknown_rm_calls = 0usize;
            assert!(matches!(
                super::super::cleanup_uninspected_temp_plan_file_for_meta(
                    &anchor,
                    &dir,
                    &owned_path,
                    Err(retry_err),
                    fs::symlink_metadata(&owned_path),
                    primary_meta.clone(),
                    &mut |p| {
                        unknown_rm_calls += 1;
                        fs::remove_file(p)
                    },
                ),
                AppError::Io { ref detail, .. }
                    if detail.contains("primary meta fail")
                        && detail.contains("refused to remove")
                        && detail.contains("retry meta fail")
            ));
            assert_eq!(unknown_rm_calls, 0);
            assert!(owned_path.is_file());

            // 2. Directory mismatch refuses removal.
            assert!(matches!(
                super::super::cleanup_uninspected_temp_plan_file_for_meta(
                    &anchor,
                    &other_dir,
                    &other_dir.join("f.tmp"),
                    Ok(owned_identity),
                    Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                    primary_meta.clone(),
                    &mut rm,
                ),
                AppError::Io { ref detail, .. } if detail.contains("refused to unlink")
            ));

            // 3. Replaced symlink refuses removal and leaves symlink intact.
            let link_target = dir.join("real.txt");
            fs::write(&link_target, b"real").ok()?;
            let sym_tmp = dir.join("sym.tmp");
            std::os::unix::fs::symlink(&link_target, &sym_tmp).ok()?;
            let sym_meta = fs::symlink_metadata(&sym_tmp).ok()?;
            assert!(matches!(
                super::super::cleanup_uninspected_temp_plan_file_for_meta(
                    &anchor,
                    &dir,
                    &sym_tmp,
                    Ok(owned_identity),
                    Ok(sym_meta),
                    primary_meta.clone(),
                    &mut rm,
                ),
                AppError::Io { ref detail, .. } if detail.contains("refused to unlink replaced")
            ));
            assert!(fs::symlink_metadata(&sym_tmp).ok()?.file_type().is_symlink());

            // 4. Replaced regular file with different inode refuses removal and preserves bytes.
            let foreign_meta = fs::symlink_metadata(&link_target).ok()?;
            assert!(matches!(
                super::super::cleanup_uninspected_temp_plan_file_for_meta(
                    &anchor,
                    &dir,
                    &link_target,
                    Ok(owned_identity),
                    Ok(foreign_meta),
                    primary_meta.clone(),
                    &mut rm,
                ),
                AppError::Io { ref detail, .. } if detail.contains("refused to unlink replaced")
            ));
            assert_eq!(fs::read(&link_target).ok().as_deref(), Some(&b"real"[..]));
            drop(owned_file);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn covers_uninspected_temp_plan_file_unlink_and_stat_error_branches() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-uninspected-tmp-stat-err").ok()?;
            let dir = tmp.path.join("state");
            fs::create_dir(&dir).ok()?;
            let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
            let mut rm = super::super::remove_plan_path;
            let primary_meta = AppError::Io {
                operation: "inspect temporary plan bindings file",
                detail: "primary meta fail".to_owned(),
            };
            let owned_path = dir.join("owned.tmp");
            let owned_file =
                fs::OpenOptions::new().create_new(true).write(true).open(&owned_path).ok()?;
            let owned_identity = super::super::PlanFileIdentity::from_file_with(
                &owned_file,
                &owned_path,
                fs::File::metadata,
            )
            .ok()?;

            // 5. Verified owned file with failing unlink surfaces both primary and unlink errors.
            let owned_meta = fs::symlink_metadata(&owned_path).ok()?;
            assert!(matches!(
                super::super::cleanup_uninspected_temp_plan_file_for_meta(
                    &anchor,
                    &dir,
                    &owned_path,
                    Ok(owned_identity),
                    Ok(owned_meta),
                    primary_meta.clone(),
                    &mut |_: &Path| Err(io::Error::other("unlink denied")),
                ),
                AppError::Io { ref detail, .. }
                    if detail.contains("primary meta fail") && detail.contains("unlink denied")
            ));

            // 6. Verified identity with NotFound path returns primary error cleanly.
            assert_eq!(
                super::super::cleanup_uninspected_temp_plan_file_for_meta(
                    &anchor,
                    &dir,
                    &dir.join("already-gone.tmp"),
                    Ok(owned_identity),
                    Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                    primary_meta.clone(),
                    &mut rm,
                ),
                primary_meta
            );

            // 7. Path lstat error surfaces both primary and stat errors.
            assert!(matches!(
                super::super::cleanup_uninspected_temp_plan_file_for_meta(
                    &anchor,
                    &dir,
                    &dir.join("stat-denied.tmp"),
                    Ok(owned_identity),
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "lstat denied")),
                    primary_meta,
                    &mut rm,
                ),
                AppError::Io { ref detail, .. } if detail.contains("lstat denied")
            ));
            drop(owned_file);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn covers_plan_dir_and_file_identity_check_helper_branches() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-identity-helpers").ok()?;
            let dir = tmp.path.join("state");
            fs::create_dir(&dir).ok()?;
            let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
            let io_err = AppError::Io { operation: "check", detail: "boom".to_owned() };
            assert!(
                super::super::ensure_plan_dir_identity_matches(Err(io_err.clone()), &dir).is_err()
            );
            let mut rm = super::super::remove_plan_path;

            // Pre-link temp verification: Unowned (dir missing), MetadataError + cleanup Ok,
            // MetadataError + cleanup Err.
            let tmp_f1 = dir.join("pre1.tmp");
            let (h1, id1) =
                super::super::create_temp_plan_bindings_file(&anchor, &dir, &tmp_f1, &mut rm)
                    .ok()?;
            assert!(matches!(
                super::super::verify_temp_plan_file_with_recovery(
                    &anchor,
                    &dir,
                    id1,
                    Ok(super::super::PlanPathIdentityCheck::Missing),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &tmp_f1,
                    "op",
                    &mut rm,
                ),
                Err(AppError::Io { ref detail, .. }) if detail.contains("removed or replaced")
            ));
            assert!(tmp_f1.is_file());
            assert!(matches!(
                super::super::verify_temp_plan_file_with_recovery(
                    &anchor,
                    &dir,
                    id1,
                    Err(io_err.clone()),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &tmp_f1,
                    "op",
                    &mut rm,
                ),
                Err(AppError::Io { operation: "check", ref detail }) if detail == "boom"
            ));
            assert!(!tmp_f1.exists());
            drop(h1);

            let tmp_f2 = dir.join("pre2.tmp");
            let (h2, id2) =
                super::super::create_temp_plan_bindings_file(&anchor, &dir, &tmp_f2, &mut rm)
                    .ok()?;
            assert!(matches!(
                super::super::verify_temp_plan_file_with_recovery(
                    &anchor,
                    &dir,
                    id2,
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    Err(io_err.clone()),
                    &tmp_f2,
                    "op",
                    &mut |_: &Path| Err(io::Error::other("pre cleanup denied")),
                ),
                Err(AppError::Io { operation: "op", ref detail })
                    if detail.contains("boom") && detail.contains("pre cleanup denied")
            ));
            drop(h2);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn covers_published_plan_target_recovery_and_owned_remove_branches() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-pub-recovery-helpers").ok()?;
            let dir = tmp.path.join("state");
            fs::create_dir(&dir).ok()?;
            let anchor = super::super::PlanDirAnchor::open(&dir).ok()?;
            let io_err = AppError::Io { operation: "check", detail: "boom".to_owned() };
            let mut rm = super::super::remove_plan_path;
            let mut sd = super::super::PlanDirAnchor::sync_all;

            let pub_f1 = dir.join("pub1.json");
            let (p1, pid1) =
                super::super::create_temp_plan_bindings_file(&anchor, &dir, &pub_f1, &mut rm)
                    .ok()?;
            assert!(matches!(
                super::super::verify_published_plan_target_with_recovery(
                    &anchor,
                    &dir,
                    pid1,
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    Err(io_err.clone()),
                    &pub_f1,
                    "pub-op",
                    &mut rm,
                    &mut sd,
                ),
                Err(AppError::Io { operation: "check", ref detail }) if detail == "boom"
            ));
            assert!(!pub_f1.exists());
            drop(p1);

            let pub_f2 = dir.join("pub2.json");
            let (p2, pid2) =
                super::super::create_temp_plan_bindings_file(&anchor, &dir, &pub_f2, &mut rm)
                    .ok()?;
            assert!(matches!(
                super::super::verify_published_plan_target_with_recovery(
                    &anchor,
                    &dir,
                    pid2,
                    Err(io_err.clone()),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &pub_f2,
                    "pub-op",
                    &mut |_: &Path| Err(io::Error::other("pub rb denied")),
                    &mut sd,
                ),
                Err(AppError::Io { operation: "pub-op", ref detail })
                    if detail.contains("boom") && detail.contains("pub rb denied")
            ));
            drop(p2);
            assert!(
                super::super::remove_owned_plan_file_for_check(
                    Ok(super::super::PlanPathIdentityCheck::Mismatch),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &dir,
                    &mut rm,
                )
                .is_err()
            );
            assert!(
                super::super::remove_owned_plan_file_for_check(
                    Err(io_err.clone()),
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    &dir,
                    &mut rm,
                )
                .is_err()
            );
            assert_eq!(
                super::super::remove_owned_plan_file_for_check(
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    Ok(super::super::PlanPathIdentityCheck::Missing),
                    &dir,
                    &mut rm,
                ),
                Ok(false)
            );
            assert!(
                super::super::remove_owned_plan_file_for_check(
                    Ok(super::super::PlanPathIdentityCheck::Matches),
                    Err(io_err),
                    &dir,
                    &mut rm,
                )
                .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn mid_flight_durable_budget_drains_healthy_jobs_and_strands_hung_workers() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("budget-drain-unit").ok()?;
            let two_yaml = "\
tasks:
- id: T-A
  title: First task
  status: pending
- id: T-B
  title: Second task
  status: pending
  depends_on:
  - T-A
";
            let plan_path = tmp.write_plan("two.yaml", two_yaml)?;

            // 1. Healthy worker hitting max_ticks=2 while T-A is Submitted drains T-A cleanly,
            //    returns Resumable (rc=3) with zero in-flight jobs, and plain --resume finishes T-B.
            let state_healthy = tmp.state_dir("state-healthy")?;
            let mut healthy_opts = base_options(plan_path.clone());
            healthy_opts.state_dir = Some(state_healthy.clone());
            healthy_opts.max_ticks = MaxTicks::const_new::<2>();
            let mut runner1 = FakeProcessRunner::new();
            runner1.push_stdout(agy_ok("a-drained"));
            assert_eq!(
                execute_plan_with_spawner(
                    &healthy_opts,
                    ThreadedProcessSpawner::new(runner1),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<2>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );
            let mut resume_opts = healthy_opts;
            resume_opts.resume = ResumeMode::Resume;
            resume_opts.max_ticks = MaxTicks::const_new::<32>();
            let mut runner2 = FakeProcessRunner::new();
            runner2.push_stdout(agy_ok("b-resumed"));
            assert!(matches!(
                execute_plan_with_spawner(
                    &resume_opts,
                    ThreadedProcessSpawner::new(runner2),
                    std::thread::sleep,
                    |_| {},
                ),
                Ok(PlanExecutionOutput::Executed(_))
            ));

            // 2. Hung worker hitting max_ticks=2 or max_blocked_polls=2 on durable --state-dir
            //    must NEVER return Resumable (rc=3); it returns JobsInDoubt (rc=4).
            let state_hung = tmp.state_dir("state-hung")?;
            let mut hung_opts = base_options(plan_path);
            hung_opts.state_dir = Some(state_hung);
            hung_opts.max_ticks = MaxTicks::const_new::<2>();
            hung_opts.max_blocked_polls = MaxBlockedPolls::const_new::<2>();
            let hung_res = execute_plan_with_spawner(&hung_opts, HangingSpawner, |_| {}, |_| {});
            assert!(matches!(hung_res, Err(AppError::JobsInDoubt(ref j)) if j.len() == 1));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Nobody knows whether the process of a panicked runner still runs. So the session must
    /// end, and neither this run nor the next one may report or repeat the `Job`.
    #[test]
    fn panicked_runner_ends_the_session_with_its_job_in_doubt_also_after_a_resume() {
        #[derive(Clone)]
        struct PanickingRunner(Arc<std::sync::atomic::AtomicUsize>);

        impl symbiote_adapter_cli::ProcessRunner for PanickingRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                let _ = self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                std::panic::resume_unwind(Box::new("planted runner panic"))
            }
        }

        /// A spawner whose handles wait for the end of the run, so that the first poll sees it.
        struct WaitingSpawner {
            inner: ThreadedProcessSpawner<PanickingRunner>,
            seen: Arc<std::sync::Mutex<Vec<ProcessError>>>,
        }

        struct WaitingHandle {
            inner: symbiote_adapter_cli::ThreadedProcessHandle,
            seen: Arc<std::sync::Mutex<Vec<ProcessError>>>,
        }

        impl ProcessSpawner for WaitingSpawner {
            type Handle = WaitingHandle;

            fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                let inner = self.inner.spawn(spec)?;
                Ok(WaitingHandle { inner, seen: Arc::clone(&self.seen) })
            }
        }

        impl SpawnedProcess for WaitingHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                let started = std::time::Instant::now();
                let mut polled = self.inner.try_wait();
                while polled == Ok(None) && started.elapsed() < std::time::Duration::from_secs(10) {
                    std::thread::yield_now();
                    polled = self.inner.try_wait();
                }
                if let (Err(error), Ok(mut seen)) = (&polled, self.seen.lock()) {
                    seen.push(error.clone());
                }
                polled
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                self.inner.kill()
            }

            fn poll_stop_status(&mut self) -> symbiote_adapter_cli::ProcessStopStatus {
                self.inner.poll_stop_status()
            }
        }

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("panicked-runner").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let mut opts = base_options(plan_path);
            opts.state_dir = tmp.state_dir("state");
            opts.max_blocked_polls = MaxBlockedPolls::const_new::<200>();
            let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let spawner = || WaitingSpawner {
                inner: ThreadedProcessSpawner::new(PanickingRunner(Arc::clone(&runs))),
                seen: Arc::clone(&seen),
            };
            let first = execute_plan_with_spawner(&opts, spawner(), |_| {}, |_| {});
            assert!(
                matches!(first, Err(AppError::JobsInDoubt(ref jobs)) if jobs.len() == 1),
                "first run: {first:?}"
            );
            assert_eq!(runs.load(std::sync::atomic::Ordering::Acquire), 1);
            assert_eq!(*seen.lock().ok()?, [ProcessError::RunnerPanicked]);

            opts.resume = ResumeMode::Resume;
            let resumed = execute_plan_with_spawner(&opts, spawner(), |_| {}, |_| {});
            assert!(
                matches!(resumed, Err(AppError::JobsInDoubt(ref jobs)) if jobs.len() == 1),
                "resumed run: {resumed:?}"
            );
            assert_eq!(runs.load(std::sync::atomic::Ordering::Acquire), 1);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persists_and_validates_capacity_in_plan_bindings_with_legacy_default() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("capacity-bindings").ok()?;
            let plan_path = tmp.write_plan(
                    "two.yaml",
                    "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
                )?;
            let state_dir = tmp.state_dir("state")?;
            let mut opts = base_options(plan_path);
            opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<4>());
            opts.state_dir = Some(state_dir.clone());
            opts.max_ticks = MaxTicks::const_new::<1>();
            assert_eq!(
                execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<1>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );

            let state_path = Path::new(state_dir.as_str());
            assert_eq!(
                super::super::load_persisted_status_plan(state_path).map(|p| p.capacity()),
                Ok(Capacity::const_new::<4>())
            );
            let bindings_path = state_path.join("plan_bindings.json");
            let mut raw_val =
                serde_json::from_str::<Value>(&fs::read_to_string(&bindings_path).ok()?).ok()?;
            assert_eq!(raw_val["format_version"], 3);
            assert_eq!(raw_val["capacity"], 4);

            // Omitting capacity on format_version >= 1 fails closed.
            if let Some(obj) = raw_val.as_object_mut() {
                drop(obj.remove("capacity"));
            }
            fs::write(&bindings_path, serde_json::to_vec(&raw_val).ok()?).ok()?;
            assert!(matches!(
                super::super::load_persisted_status_plan(state_path),
                Err(AppError::InvalidConfig { field: "capacity", .. })
            ));

            // Legitimate legacy v0 (omitting both format_version and capacity) defaults to Capacity(1).
            let mut v0_val = raw_val.clone();
            if let Some(obj) = v0_val.as_object_mut() {
                drop(obj.remove("format_version"));
            }
            fs::write(&bindings_path, serde_json::to_vec(&v0_val).ok()?).ok()?;
            assert_eq!(
                super::super::load_persisted_status_plan(state_path).map(|p| p.capacity()),
                Ok(Capacity::const_new::<1>())
            );

            // Invalid capacity values fail closed on BOTH --resume and status/reconcile loader.
            let mut resume_opts = opts;
            resume_opts.resume = ResumeMode::Resume;
            resume_opts.max_ticks = MaxTicks::const_new::<32>();
            for (bad, expected_field) in [
                (Value::Null, "state_dir"),
                (serde_json::json!(0), "state_dir"),
                (serde_json::json!(65), "capacity"),
                (serde_json::json!(2048), "state_dir"),
            ] {
                let mut bad_val = raw_val.clone();
                if let Some(obj) = bad_val.as_object_mut() {
                    drop(obj.insert("capacity".to_owned(), bad));
                }
                fs::write(&bindings_path, serde_json::to_vec(&bad_val).ok()?).ok()?;
                assert!(matches!(
                    execute_plan_with_spawner(
                        &resume_opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    ),
                    Err(AppError::InvalidConfig { field, .. }) if field == expected_field
                ));
                assert!(matches!(
                    super::super::load_persisted_status_plan(state_path),
                    Err(AppError::InvalidConfig { field, .. }) if field == expected_field
                ));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    macro_rules! stateless_plan_worker_port_boilerplate {
        () => {
            fn send_cancel(
                &mut self,
                _job: symbiote_kernel::JobId,
                _signal: symbiote_runtime::CancelSignal,
            ) {
            }

            fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
                self.poll_report()
            }

            fn poll_sequenced_report(
                &mut self,
            ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
                None
            }

            fn acknowledge_report(&mut self, _job: symbiote_kernel::JobId) {}

            fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
                None
            }

            fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
                None
            }

            fn job_ownership(
                &self,
                _job: symbiote_kernel::JobId,
            ) -> symbiote_runtime::WorkerJobOwnership {
                symbiote_runtime::WorkerJobOwnership::Unknown
            }

            fn next_job_deadline(
                &self,
                _target: symbiote_runtime::JobDeadlineTarget,
            ) -> Option<symbiote_kernel::EpochMillis> {
                None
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
                expected: symbiote_runtime::SessionBinding,
            ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                symbiote_runtime::verify_worker_session_binding(
                    self.session_binding(),
                    self.retention_state(),
                    expected,
                )
            }

            fn bind_session(
                &mut self,
                _binding: symbiote_runtime::SessionBinding,
            ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                Ok(())
            }

            fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
                None
            }

            fn verify_session_binding_with_context(
                &self,
                expected: symbiote_runtime::SessionBinding,
                _expected_initial_context: &symbiote_runtime::Context<String>,
            ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                self.verify_session_binding(expected)
            }

            fn bind_session_with_context(
                &mut self,
                binding: symbiote_runtime::SessionBinding,
                _initial_context: &symbiote_runtime::Context<String>,
            ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                self.bind_session(binding)
            }

            fn restore_job_report_cursor(
                &mut self,
                _job: symbiote_kernel::JobId,
                _cursor: symbiote_runtime::JobReportCursor,
            ) {
            }

            fn deliver_steering_guidance(
                &mut self,
                _job: symbiote_kernel::JobId,
                _guidance: &[symbiote_runtime::SteeringGuidance],
            ) {
            }
        };
    }

    #[derive(Default)]
    struct PassiveBudgetWorker;

    impl symbiote_runtime::WorkerPort<String> for PassiveBudgetWorker {
        fn dispatch(
            &mut self,
            _job: symbiote_runtime::DispatchedJob<String>,
        ) -> Result<(), symbiote_runtime::WorkerError> {
            Ok(())
        }

        fn producer_provenance(
            &self,
            _job: &symbiote_runtime::DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            None
        }

        stateless_plan_worker_port_boilerplate!();
    }

    type PassiveBudgetCoordinator = symbiote_runtime::Coordinator<
        String,
        symbiote_runtime::InMemoryEventLogStore,
        symbiote_atlas::InMemoryPatternCatalog<
            symbiote_kernel::CapabilityId,
            symbiote_petri::GuardTag,
        >,
        PassiveBudgetWorker,
        symbiote_runtime::DeterministicEnv,
        symbiote_scheduler::CausalFifoRanker,
    >;

    fn setup_in_doubt_plan_coord(
        tmp: &TempPlanDir,
        name: &str,
        yaml: &str,
        sid: symbiote_kernel::SessionId,
    ) -> Option<(symbiote_plan::CompiledPlan, PassiveBudgetCoordinator)> {
        let path = tmp.write_plan(name, yaml)?;
        let compiled = load_and_compile_plan(&path, PlanFilterMode::Runnable).ok()?;
        let policy = symbiote_scheduler::SchedulerPolicy::new(
            Capacity::const_new::<1>(),
            symbiote_scheduler::CausalFifoRanker,
        );
        let mut coord = symbiote_runtime::Coordinator::new(
            symbiote_runtime::InMemoryEventLogStore::new(),
            symbiote_atlas::InMemoryPatternCatalog::new(),
            PassiveBudgetWorker,
            symbiote_runtime::DeterministicEnv::new(),
            policy,
            symbiote_context::ContextStore::<String>::new(),
        );
        coord
            .start_session(
                sid,
                compiled.workflow().clone(),
                symbiote_context::Context::empty(),
                symbiote_petri::GuardTag::const_new::<1>(),
            )
            .ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(symbiote_runtime::TickKind::Progressed));
        assert!(
            super::super::check_normal_in_doubt_halt(coord.view(), &compiled, &mut |_| {}).is_ok()
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(symbiote_runtime::TickKind::Progressed));
        coord.mark_in_doubt(symbiote_kernel::JobId::const_new::<1>()).ok()?;
        Some((compiled, coord))
    }

    pub(crate) fn check_explicit_policy(raw: u64) {
        use symbiote_kernel::{JobId, RetrySafetyEvidence, RetryWitnessId, SessionId};
        let tmp = TempPlanDir::new("explicit-policy").expect("directory");
        let (compiled, mut coord) = setup_in_doubt_plan_coord(
            &tmp,
            "task.yaml",
            "tasks:\n- id: T-1\n  title: Golden task\n  status: pending\n",
            SessionId::const_new::<1>(),
        )
        .expect("job in doubt");
        fs::write(
            tmp.path.join("plan_bindings.json"),
            include_str!("../fixtures/plan_bindings_v1.json"),
        )
        .expect("bindings");
        let plan = super::super::load_persisted_status_plan(&tmp.path).expect("status plan");
        let job = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::explicit_policy(
            RetryWitnessId::try_from_u64(raw).expect("witness"),
        );
        coord.record_retry_evidence(job, evidence).expect("partial reconciliation");

        let (_, disposition) =
            crate::status::classify_offline_status_disposition(coord.view(), &plan)
                .expect("status");
        let recovery =
            super::super::execution::step_synthetic_in_doubt_recovery_dyn(&mut coord, &compiled);

        assert_eq!(disposition, crate::StatusDisposition::InDoubt);
        assert_eq!(recovery, Ok(None));
    }

    /// Bound to `spec/features/app.feature` (`@APP-59`).
    #[test]
    fn leaves_explicit_policy_evidence_for_reconciliation() {
        check_explicit_policy(1);
    }

    #[test]
    fn classifies_external_and_synthetic_in_doubt_budget_stops() {
        use symbiote_kernel::SessionId;
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("budget-stop-classify").ok()?;
            let policy = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);

            let (ext_compiled, ext_coord) = setup_in_doubt_plan_coord(
                &tmp,
                "ext.yaml",
                "tasks:\n- id: T-1\n  title: Ext\n  status: pending\n",
                SessionId::const_new::<1>(),
            )?;
            let ext_stop = super::super::classify_budget_stop(
                ext_coord.view(),
                &ext_compiled,
                policy,
                crate::plan_runner::execution::StatePersistenceMode::Durable,
                &crate::plan_runner::execution::LoopProgress::default(),
            );
            assert!(matches!(
                ext_stop,
                super::super::BudgetStopDisposition::Stranded(ref list) if list.len() == 1
            ));

            let (fork_compiled, fork_coord) = setup_in_doubt_plan_coord(
                &tmp,
                "fork.yaml",
                "tasks:\n- id: T-1\n  title: A\n  status: pending\n- id: T-2\n  title: B\n  status: pending\n",
                SessionId::const_new::<2>(),
            )?;
            assert!(
                super::super::check_normal_in_doubt_halt(
                    fork_coord.view(),
                    &fork_compiled,
                    &mut |_| {}
                )
                .is_ok()
            );
            let fork_stop = super::super::classify_budget_stop(
                fork_coord.view(),
                &fork_compiled,
                policy,
                crate::plan_runner::execution::StatePersistenceMode::Durable,
                &crate::plan_runner::execution::LoopProgress::default(),
            );
            assert!(matches!(
                fork_stop,
                super::super::BudgetStopDisposition::Stopped(verified)
                    if verified.resumability() == BudgetStopResumability::Resumable
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn durable_budget_stop_rejects_resumable_when_external_in_doubt_exists_despite_spare_capacity()
    {
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{JobId, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("budget-spare-ext-in-doubt").ok()?;
            let policy3 = SchedulerPolicy::new(Capacity::const_new::<3>(), CausalFifoRanker);
            let three_path = tmp.write_plan(
                "three-ext-indoubt.yaml",
                "tasks:\n- id: T-1\n  title: One\n  status: pending\n- id: T-2\n  title: Two\n  status: pending\n- id: T-3\n  title: Three\n  status: pending\n",
            )?;
            let three_compiled =
                load_and_compile_plan(&three_path, PlanFilterMode::Runnable).ok()?;
            let mut spare_coord: symbiote_runtime::Coordinator<
                String,
                symbiote_runtime::InMemoryEventLogStore,
                symbiote_atlas::InMemoryPatternCatalog<
                    symbiote_kernel::CapabilityId,
                    symbiote_petri::GuardTag,
                >,
                ForkOnceWorker,
                symbiote_runtime::DeterministicEnv,
                CausalFifoRanker,
                symbiote_runtime::NoopContextSink,
                symbiote_runtime::InMemoryArtifactStore,
            > = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                ForkOnceWorker { reports: std::collections::VecDeque::new() },
                symbiote_runtime::DeterministicEnv::new(),
                policy3,
                ContextStore::<String>::new(),
            );
            drop(
                spare_coord
                    .start_session(
                        SessionId::const_new::<3>(),
                        three_compiled.workflow().clone(),
                        Context::try_new(vec!["init".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            for _ in 0..8 {
                drop(spare_coord.tick().ok()?);
            }
            drop(spare_coord.mark_in_doubt(JobId::const_new::<2>()).ok()?);
            assert_eq!(
                crate::status::classify_capacity_progress(spare_coord.view(), policy3),
                crate::status::CapacityProgressState::CanProgress
            );
            let spare_stop = super::super::classify_budget_stop(
                spare_coord.view(),
                &three_compiled,
                policy3,
                crate::plan_runner::execution::StatePersistenceMode::Durable,
                &crate::plan_runner::execution::LoopProgress::default(),
            );
            assert!(matches!(
                spare_stop,
                super::super::BudgetStopDisposition::Stranded(ref list)
                    if list.len() == 1 && list[0].job_id == JobId::const_new::<2>()
            ));
            let transient_stop = super::super::classify_budget_stop(
                spare_coord.view(),
                &three_compiled,
                policy3,
                crate::plan_runner::execution::StatePersistenceMode::Transient,
                &crate::plan_runner::execution::LoopProgress::default(),
            );
            assert!(matches!(
                transient_stop,
                super::super::BudgetStopDisposition::Stopped(verified)
                    if verified.resumability() == BudgetStopResumability::Transient
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_fresh_dir_parent_traversal_and_bindings_loader_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-and-fresh-edge").ok()?;

            let reg_file = tmp.path.join("not-a-dir");
            fs::write(&reg_file, b"hello").ok()?;
            let file_state = tmp.state_dir("not-a-dir")?;
            assert!(matches!(
                super::super::validate_fresh_dir_readonly(&file_state, &reg_file),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let locked_dir = tmp.path.join("unreadable-dir");
                fs::create_dir(&locked_dir).ok()?;
                let locked_state = tmp.state_dir("unreadable-dir")?;
                fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).ok()?;
                let read_err =
                    super::super::validate_fresh_dir_readonly(&locked_state, &locked_dir);
                fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700)).ok()?;
                assert!(matches!(
                    read_err,
                    Ok(()) | Err(AppError::Io { operation: "read state directory", .. })
                ));
            }

            let lead_dotdot =
                StateDirPath::try_new("../symbiote-traversal-check".to_owned()).ok()?;
            assert!(
                super::super::reject_parent_traversal_through_missing_dir(
                    &lead_dotdot,
                    Path::new(lead_dotdot.as_str())
                )
                .is_ok()
            );
            let missing_parent = StateDirPath::try_new(
                tmp.path.join("does-not-exist/../child").to_str()?.to_owned(),
            )
            .ok()?;
            assert!(matches!(
                super::super::reject_parent_traversal_through_missing_dir(
                    &missing_parent,
                    Path::new(missing_parent.as_str())
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            #[cfg(unix)]
            {
                let dir_as_bindings = tmp.path.join("bindings-is-dir");
                fs::create_dir_all(dir_as_bindings.join("plan_bindings.json")).ok()?;
                assert!(matches!(
                    super::super::bindings::load_plan_bindings(&dir_as_bindings),
                    Err(AppError::Io { operation: "open plan bindings file", .. })
                ));

                let fifo_dir = tmp.path.join("bindings-is-fifo");
                fs::create_dir_all(&fifo_dir).ok()?;
                let fifo_path = fifo_dir.join("plan_bindings.json");
                let mkfifo = std::process::Command::new("mkfifo").arg(&fifo_path).status().ok()?;
                assert!(mkfifo.success());
                let start = std::time::Instant::now();
                assert!(matches!(
                    super::super::bindings::load_plan_bindings(&fifo_dir),
                    Err(AppError::Io { operation: "open plan bindings file", ref detail })
                        if detail.contains("not a regular file")
                ));
                assert!(matches!(
                    super::super::bindings::load_persisted_status_plan(&fifo_dir),
                    Err(AppError::Io { operation: "open plan bindings file", ref detail })
                        if detail.contains("not a regular file")
                ));
                assert!(start.elapsed() < std::time::Duration::from_secs(2));
            }
            let oversized_dir = tmp.path.join("bindings-oversized");
            fs::create_dir(&oversized_dir).ok()?;
            fs::write(
                oversized_dir.join("plan_bindings.json"),
                vec![b' '; super::super::MAX_PLAN_BINDINGS_BYTES + 1],
            )
            .ok()?;
            assert!(matches!(
                super::super::bindings::load_plan_bindings(&oversized_dir),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn write_test_bindings(
        tmp: &TempPlanDir,
        name: &str,
        bindings: &super::super::PersistedPlanBindings,
    ) -> Option<PathBuf> {
        let dir = tmp.path.join(name);
        fs::create_dir(&dir).ok()?;
        fs::write(dir.join("plan_bindings.json"), serde_json::to_vec(bindings).ok()?).ok()?;
        Some(dir)
    }

    fn write_json_bindings(
        tmp: &TempPlanDir,
        name: &str,
        base: &Value,
        mutate: impl FnOnce(&mut Value),
    ) -> Option<PathBuf> {
        let mut val = base.clone();
        mutate(&mut val);
        let dir = tmp.path.join(name);
        fs::create_dir(&dir).ok()?;
        fs::write(dir.join("plan_bindings.json"), serde_json::to_vec(&val).ok()?).ok()?;
        Some(dir)
    }

    #[test]
    fn covers_resume_plan_verification_and_legacy_bindings_variants() {
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{ExecutionState, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-verify-edge").ok()?;
            let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let expected = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );

            let verify = |dir: &Path, view: symbiote_kernel::ExecutionView<'_>| {
                super::super::verify_resumed_plan(
                    dir,
                    view,
                    &compiled,
                    steps.as_slice(),
                    &expected,
                    PlanCapacity::Default,
                    None,
                )
            };

            let empty_state = ExecutionState::new();
            assert!(matches!(
                verify(&tmp.path, empty_state.view()),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));

            let mut coord: PassiveBudgetCoordinator = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                PassiveBudgetWorker,
                symbiote_runtime::DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        compiled.workflow().clone(),
                        Context::try_new(vec!["init".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );

            let base_json = serde_json::to_value(&expected).ok()?;
            let legacy_model_dir =
                write_json_bindings(&tmp, "legacy-model-mismatch", &base_json, |v| {
                    if let Some(obj) = v.as_object_mut() {
                        drop(obj.remove("provider"));
                        drop(
                            obj.insert(
                                "model".to_owned(),
                                Value::String("legacy-model".to_owned()),
                            ),
                        );
                    }
                })?;
            assert!(matches!(
                verify(&legacy_model_dir, coord.view()),
                Err(AppError::InvalidConfig { field: "model", .. })
            ));

            let legacy_base_dir = write_json_bindings(&tmp, "legacy-base-none", &base_json, |v| {
                if let Some(obj) = v.as_object_mut() {
                    drop(obj.remove("base_dir"));
                }
            })?;
            assert!(verify(&legacy_base_dir, coord.view()).is_ok());

            let mut filter_mismatch = expected.clone();
            filter_mismatch.filter = PlanFilterMode::All;
            let filter_dir = write_test_bindings(&tmp, "filter-mismatch", &filter_mismatch)?;
            assert!(matches!(
                verify(&filter_dir, coord.view()),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn session_run_config_enforces_structural_equality_and_legacy_projection() {
        let checked = (|| -> Option<()> {
            let base_cfg = super::super::SessionRunConfig {
                worker_mode: CliExecutionMode::ReadOnly,
                catalog: CatalogMode::None,
                provider: CliProviderChoice::Agy,
                model: None,
                base_dir: symbiote_adapter_cli::WorkingDir::try_new("/tmp/base-a".to_owned())
                    .ok()?,
                capacity: Capacity::const_new::<2>(),
                task_timeout: symbiote::TaskTimeout::DEFAULT,
                pass_env: Vec::new(),
                pass_secret_env: Vec::new(),
                gate_loop: None,
            };
            assert_eq!(base_cfg.scheduler_policy().capacity(), Capacity::const_new::<2>());
            assert_eq!(base_cfg.verify_structural_match(&base_cfg), Ok(()));

            let mut diff_capacity = base_cfg.clone();
            diff_capacity.capacity = Capacity::const_new::<4>();
            assert!(matches!(
                base_cfg.verify_structural_match(&diff_capacity),
                Err(AppError::InvalidConfig { field: "capacity", .. })
            ));

            let mut diff_mode = base_cfg.clone();
            diff_mode.worker_mode = CliExecutionMode::WorkspaceWrite;
            assert!(matches!(
                base_cfg.verify_structural_match(&diff_mode),
                Err(AppError::InvalidConfig { field: "worker_mode", .. })
            ));

            let mut diff_catalog = base_cfg.clone();
            diff_catalog.catalog = CatalogMode::Starter;
            assert!(matches!(
                base_cfg.verify_structural_match(&diff_catalog),
                Err(AppError::InvalidConfig { field: "catalog", .. })
            ));

            let mut diff_provider = base_cfg.clone();
            diff_provider.provider = CliProviderChoice::Codex;
            assert!(matches!(
                base_cfg.verify_structural_match(&diff_provider),
                Err(AppError::InvalidConfig { field: "provider", .. })
            ));

            let mut diff_model = base_cfg.clone();
            diff_model.model =
                Some(symbiote_adapter_llm::ModelName::try_new("gpt-5".to_owned()).ok()?);
            assert!(matches!(
                base_cfg.verify_structural_match(&diff_model),
                Err(AppError::InvalidConfig { field: "model", .. })
            ));

            let mut diff_pass_env = base_cfg.clone();
            diff_pass_env.pass_env =
                vec![symbiote_adapter_cli::OperationalEnvVarName::try_new("RUST_LOG").ok()?];
            assert!(matches!(
                base_cfg.verify_structural_match(&diff_pass_env),
                Err(AppError::InvalidConfig { field: "pass_env", .. })
            ));

            let mut diff_pass_secret = base_cfg.clone();
            diff_pass_secret.pass_secret_env =
                vec![symbiote_adapter_cli::SecretEnvVarName::try_new("OPENAI_API_KEY").ok()?];
            assert!(matches!(
                base_cfg.verify_structural_match(&diff_pass_secret),
                Err(AppError::InvalidConfig { field: "pass_secret_env", .. })
            ));

            let mut diff_base = base_cfg.clone();
            diff_base.base_dir =
                symbiote_adapter_cli::WorkingDir::try_new("/tmp/base-b".to_owned()).ok()?;
            assert!(matches!(
                base_cfg.verify_structural_match(&diff_base),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn legacy_run_config_projection_and_oversized_env_passthrough_decode_fail_closed() {
        let checked = (|| -> Option<()> {
            let base_cfg = super::super::SessionRunConfig {
                worker_mode: CliExecutionMode::ReadOnly,
                catalog: CatalogMode::None,
                provider: CliProviderChoice::Agy,
                model: None,
                base_dir: symbiote_adapter_cli::WorkingDir::try_new("/tmp/base-a".to_owned())
                    .ok()?,
                capacity: Capacity::const_new::<2>(),
                task_timeout: symbiote::TaskTimeout::DEFAULT,
                pass_env: Vec::new(),
                pass_secret_env: Vec::new(),
                gate_loop: None,
            };
            let legacy_omitted = super::super::PersistedRunConfig::Legacy(
                super::super::bindings::LegacySessionRunConfig {
                    worker_mode: base_cfg.worker_mode,
                    catalog: base_cfg.catalog,
                    provider: None,
                    model: None,
                    base_dir: None,
                    capacity: base_cfg.capacity,
                    task_timeout: symbiote::TaskTimeout::DEFAULT,
                    pass_env: Vec::new(),
                    pass_secret_env: Vec::new(),
                },
            );
            let rel_syn = super::super::bindings::PersistedPlanBinding {
                capability_id: symbiote_kernel::CapabilityId::const_new::<1>(),
                transition_id: symbiote_petri::TransitionId::const_new::<1>(),
                kind: PlanStepKind::PlanFork,
                task_id: None,
                title: None,
                description: None,
                git_branch: None,
                working_dir: Some("relative/path".to_owned()),
                try_number: None,
                max_tries: None,
            };
            assert!(matches!(
                legacy_omitted.resolve_for_resume(
                    &base_cfg,
                    PlanCapacity::Default,
                    None,
                    &[rel_syn]
                ),
                Err(AppError::InvalidConfig { field: "plan_path", .. })
            ));
            let legacy_no_provider_with_base = super::super::PersistedRunConfig::Legacy(
                super::super::bindings::LegacySessionRunConfig {
                    worker_mode: base_cfg.worker_mode,
                    catalog: base_cfg.catalog,
                    provider: None,
                    model: None,
                    base_dir: Some(base_cfg.base_dir.clone()),
                    capacity: base_cfg.capacity,
                    task_timeout: symbiote::TaskTimeout::DEFAULT,
                    pass_env: Vec::new(),
                    pass_secret_env: Vec::new(),
                },
            );
            assert_eq!(
                legacy_no_provider_with_base.resolve_for_resume(
                    &base_cfg,
                    PlanCapacity::Default,
                    None,
                    &[]
                ),
                Ok(base_cfg)
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn oversized_persisted_env_passthrough_decode_fails_closed() {
        let checked = (|| -> Option<()> {
            let too_many_ops: Vec<String> = (0..=symbiote_adapter_cli::MAX_OPERATIONAL_ENV_VARS)
                .map(|i| format!("APP_OPT_{i}"))
                .collect();
            let ops_payload = serde_json::to_vec(&serde_json::json!({
                "format_version": 2,
                "filter": "runnable",
                "worker_mode": "read-only",
                "catalog": "none",
                "provider": "agy",
                "model": null,
                "base_dir": "/tmp/base-a",
                "capacity": 2,
                "pass_env": too_many_ops,
                "bindings": []
            }))
            .ok()?;
            assert!(matches!(
                super::super::decode_plan_bindings_bytes(
                    &ops_payload,
                    Path::new("plan_bindings.json")
                ),
                Err(AppError::InvalidConfig { field: "pass_env", .. })
            ));

            let too_many_secs: Vec<String> = (0..=symbiote_adapter_cli::MAX_SECRET_ENV_VARS)
                .map(|i| format!("APP_KEY_{i}"))
                .collect();
            let secs_payload = serde_json::to_vec(&serde_json::json!({
                "format_version": 2,
                "filter": "runnable",
                "worker_mode": "read-only",
                "catalog": "none",
                "provider": "agy",
                "model": null,
                "base_dir": "/tmp/base-a",
                "capacity": 2,
                "pass_secret_env": too_many_secs,
                "bindings": []
            }))
            .ok()?;
            assert!(matches!(
                super::super::decode_plan_bindings_bytes(
                    &secs_payload,
                    Path::new("plan_bindings.json")
                ),
                Err(AppError::InvalidConfig { field: "pass_secret_env", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn locked_resume_validation_refuses_an_artifact_lost_after_the_readonly_pass() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("locked-artifact-check").ok()?;
            let plan_path = tmp.write_plan(
                "two.yaml",
                "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
            )?;
            let state_dir = tmp.state_dir("state")?;
            let mut opts = base_options(plan_path.clone());
            opts.state_dir = Some(state_dir.clone());
            opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());
            opts.max_ticks = MaxTicks::const_new::<4>();
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(
                r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":["a"]}}"#,
            );
            assert!(matches!(
                execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(runner),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded { .. })
            ));

            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let expected = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let dir = Path::new(state_dir.as_str());
            let persistence = symbiote_runtime::SessionPersistence::open_readonly(dir).ok()?;
            let snapshot = persistence.load_readonly_event_log_snapshot().ok()?;
            let contexts = persistence.load_readonly_contexts::<String>().ok()?;
            let validate = || {
                super::super::validate_resume_snapshot_and_plan(
                    &state_dir,
                    dir,
                    &snapshot,
                    &contexts,
                    &compiled,
                    steps.as_slice(),
                    &expected,
                    opts.capacity,
                )
                .map(drop)
            };
            assert_eq!(validate(), Ok(()));

            fs::remove_dir_all(dir.join(symbiote_runtime::ARTIFACTS_DIR_NAME)).ok()?;
            assert!(matches!(
                validate(),
                Err(AppError::InvalidConfig { field: "state_dir", detail })
                    if detail.contains("unavailable producer artifact for job 1")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_validate_resume_event_snapshot_empty_and_conflict() {
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::SessionId;
        use symbiote_petri::GuardTag;
        use symbiote_runtime::{EventLogSnapshot, RuntimeError};
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-snap-edge").ok()?;
            let plan_path = tmp.write_plan("diamond.yaml", DIAMOND_PLAN_YAML)?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let expected = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let mut coord: PassiveBudgetCoordinator = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                PassiveBudgetWorker,
                symbiote_runtime::DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            let started_ev = coord
                .start_session(
                    SessionId::const_new::<1>(),
                    compiled.workflow().clone(),
                    Context::try_new(vec!["init".to_owned()]).ok()?,
                    GuardTag::const_new::<1>(),
                )
                .ok()?;
            let snap_dir = tmp.path.join("snap-state");
            fs::create_dir(&snap_dir).ok()?;
            let state_dir = tmp.state_dir("snap-state")?;
            let empty_snap = EventLogSnapshot::default();
            assert!(matches!(
                super::super::resume::validate_resume_event_snapshot(
                    &state_dir,
                    &snap_dir,
                    &empty_snap,
                    &compiled,
                    steps.as_slice(),
                    &expected,
                    PlanCapacity::Default,
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            let conflict_snap = EventLogSnapshot {
                accepted: coord.view().event_log().accepted().to_vec(),
                rejected: vec![started_ev.id()],
            };
            assert!(matches!(
                super::super::resume::validate_resume_event_snapshot(
                    &state_dir,
                    &snap_dir,
                    &conflict_snap,
                    &compiled,
                    steps.as_slice(),
                    &expected,
                    PlanCapacity::Default,
                ),
                Err(AppError::Runtime(RuntimeError::SnapshotConflict(id))) if id == started_ev.id()
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_snapshot_context_checks_for_composite_facts() {
        use symbiote_context::{Context, ContextStore};
        use symbiote_event_log::{EventId, EventLog, Proposal};
        use symbiote_kernel::{
            CompositeEntryRejectionReason, Fact, KernelToken, ROOT_SCOPE_ID, RevisionId,
            ScopeInstanceId,
        };
        use symbiote_petri::{GuardTag, TransitionId};
        use symbiote_runtime::RuntimeError;

        let checked = (|| -> Option<()> {
            let mut ctx_store = ContextStore::<String>::new();
            let present_ctx =
                ctx_store.intern(Context::try_new(vec!["p".to_owned()]).ok()?).ok()?;
            let missing_ctx = {
                let mut other = ContextStore::<String>::new();
                let _ = other.intern(Context::try_new(vec!["first".to_owned()]).ok()?).ok()?;
                other.intern(Context::try_new(vec!["missing-unique-ctx".to_owned()]).ok()?).ok()?
            };
            let mut ev_log = EventLog::<Fact>::new();
            let origin_ev = EventId::try_new(1, 1).ok()?;
            let tok_present = KernelToken::new(origin_ev, present_ctx, GuardTag::const_new::<1>());
            let tok_missing = KernelToken::new(origin_ev, missing_ctx, GuardTag::const_new::<1>());
            let rejected_ev = ev_log
                .admit(
                    Proposal::new(
                        origin_ev,
                        Fact::CompositeEntryRejected {
                            parent_scope: ROOT_SCOPE_ID,
                            parent_revision: RevisionId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            consumed_tokens: vec![tok_present],
                            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            causes: vec![],
                        },
                    ),
                    |_, _| Ok::<_, ()>(()),
                )
                .ok()?;
            let exited_ev = ev_log
                .admit(
                    Proposal::new(
                        EventId::try_new(1, 2).ok()?,
                        Fact::CompositeExited {
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            parent_scope: ROOT_SCOPE_ID,
                            exit_token: tok_present,
                            causes: vec![],
                        },
                    ),
                    |_, _| Ok::<_, ()>(()),
                )
                .ok()?;
            let entered_ev = ev_log
                .admit(
                    Proposal::new(
                        EventId::try_new(1, 4).ok()?,
                        Fact::CompositeEntered {
                            parent_scope: ROOT_SCOPE_ID,
                            parent_revision: RevisionId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            consumed_tokens: vec![tok_present],
                            entry_context_id: present_ctx,
                            entry_outcome: GuardTag::const_new::<1>(),
                            causes: vec![],
                        },
                    ),
                    |_, _| Ok::<_, ()>(()),
                )
                .ok()?;
            assert!(
                super::super::verify_snapshot_contexts_present(
                    &[rejected_ev, exited_ev, entered_ev],
                    &ctx_store
                )
                .is_ok()
            );
            let missing_exited = ev_log
                .admit(
                    Proposal::new(
                        EventId::try_new(1, 3).ok()?,
                        Fact::CompositeExited {
                            child_scope: ScopeInstanceId::const_new::<2>(),
                            parent_scope: ROOT_SCOPE_ID,
                            exit_token: tok_missing,
                            causes: vec![],
                        },
                    ),
                    |_, _| Ok::<_, ()>(()),
                )
                .ok()?;
            assert!(matches!(
                super::super::verify_snapshot_contexts_present(&[missing_exited], &ctx_store),
                Err(AppError::Runtime(RuntimeError::IncompleteContextRecovery(id)))
                    if id == missing_ctx
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_snapshot_context_checks_for_session_lifecycle_facts() {
        use symbiote_context::{Context, ContextStore};
        use symbiote_event_log::{EventId, EventLog, Proposal};
        use symbiote_kernel::{Fact, SessionId};

        let checked = (|| -> Option<()> {
            let mut ctx_store = ContextStore::new();
            let present_ctx =
                ctx_store.intern(Context::try_new(vec!["ok".to_owned()]).ok()?).ok()?;
            let mut ev_log = EventLog::new();
            let completed_ev = ev_log
                .admit(
                    Proposal::new(
                        EventId::try_new(1, 1).ok()?,
                        Fact::SessionCompleted {
                            session: SessionId::const_new::<1>(),
                            head_context_id: present_ctx,
                            causes: vec![],
                        },
                    ),
                    |_, _| Ok::<_, ()>(()),
                )
                .ok()?;
            let updated_ev = ev_log
                .admit(
                    Proposal::new(
                        EventId::try_new(1, 2).ok()?,
                        Fact::ContextUpdated {
                            session: SessionId::const_new::<1>(),
                            previous_head: present_ctx,
                            context_id: present_ctx,
                            causes: vec![],
                        },
                    ),
                    |_, _| Ok::<_, ()>(()),
                )
                .ok()?;
            assert!(
                super::super::verify_snapshot_contexts_present(
                    &[completed_ev, updated_ev],
                    &ctx_store
                )
                .is_ok()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_report_refused_driver_and_in_doubt_list_bounds() {
        use symbiote_context::{Context, ContextStore};
        use symbiote_event_log::EventId;
        use symbiote_kernel::{JobId, ROOT_SCOPE_ID, SessionId};
        use symbiote_petri::{GuardTag, TransitionId};
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("exec-report-refused").ok()?;

            let sample = InDoubtJobSummary {
                job_id: JobId::const_new::<1>(),
                scope_id: ROOT_SCOPE_ID,
                transition_id: TransitionId::const_new::<1>(),
                task_id: None,
            };
            assert!(
                InDoubtJobList::try_new(vec![sample; symbiote_event_log::DEFAULT_MAX_EVENTS + 1])
                    .is_err()
            );

            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path);
            let mut coord: PassiveBudgetCoordinator = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                PassiveBudgetWorker,
                symbiote_runtime::DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        compiled.workflow().clone(),
                        Context::try_new(vec!["init".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            let params = PlanLoopParams {
                options: &opts,
                compiled: &compiled,
                steps: &[],
                effective_capacity: opts.capacity.resolve_fresh(),
                max_ticks: opts.max_ticks,
                poll_ms: opts.poll_ms,
                max_blocked_polls: opts.max_blocked_polls,
            };
            let mut counts = super::super::execution::LoopProgress::default();
            let mut consecutive_blocked = 1;
            let mut lines = Vec::new();
            let action = super::super::execution::apply_tick_outcome(
                symbiote_runtime::TickOutcome::ReportRefused {
                    id: EventId::try_new(1, 9).ok()?,
                    reason: symbiote_runtime::ReportRefusalReason::DomainRejected(
                        symbiote_kernel::KernelError::UnknownJob(
                            symbiote_kernel::JobId::const_new::<1>(),
                        ),
                    ),
                },
                coord.view(),
                &params,
                super::super::execution::LoopMode::Normal,
                &mut counts,
                &mut consecutive_blocked,
                &mut |_, _| Ok(()),
                &mut |line| lines.push(line.to_owned()),
            )
            .ok()?;
            assert!(action.is_none());
            assert_eq!(consecutive_blocked, 0);
            assert!(lines.iter().any(|l| l.contains("report_refused")));
            let completed = super::super::execution::apply_tick_outcome(
                symbiote_runtime::TickOutcome::Completed(Vec::new()),
                coord.view(),
                &params,
                super::super::execution::LoopMode::Normal,
                &mut counts,
                &mut consecutive_blocked,
                &mut |_, _| Ok(()),
                &mut |line| lines.push(line.to_owned()),
            )
            .ok()?;
            assert!(matches!(completed, Some(Ok(tokens)) if tokens.is_empty()));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn apply_tick_outcome_emits_report_dropped_ndjson_and_resets_blocked() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-report-dropped").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: One\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path);
            let coord = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::<
                    symbiote_kernel::CapabilityId,
                    symbiote_petri::GuardTag,
                >::new(),
                ForkOnceWorker { reports: std::collections::VecDeque::new() },
                symbiote_runtime::DeterministicEnv::new(),
                symbiote_scheduler::SchedulerPolicy::new(
                    opts.capacity.resolve_fresh(),
                    symbiote_scheduler::CausalFifoRanker,
                ),
                symbiote_context::ContextStore::<String>::new(),
            );
            let params = PlanLoopParams {
                options: &opts,
                compiled: &compiled,
                steps: &[],
                effective_capacity: opts.capacity.resolve_fresh(),
                max_ticks: opts.max_ticks,
                poll_ms: opts.poll_ms,
                max_blocked_polls: opts.max_blocked_polls,
            };
            let mut counts = super::super::execution::LoopProgress::default();
            let mut consecutive_blocked = 2;
            let mut lines = Vec::new();
            let outcome = symbiote_runtime::TickOutcome::ReportDropped {
                job: symbiote_kernel::JobId::const_new::<1>(),
                cause: symbiote_runtime::ReportDropCause::NumberUsed {
                    seq: symbiote_runtime::JobReportSeq::INITIAL,
                    other_recorded: true,
                },
            };
            let action = super::super::execution::apply_tick_outcome(
                outcome,
                coord.view(),
                &params,
                super::super::execution::LoopMode::Normal,
                &mut counts,
                &mut consecutive_blocked,
                &mut |_, _| Ok(()),
                &mut |line| lines.push(line.to_owned()),
            )
            .ok()?;
            assert!(action.is_none());
            assert_eq!(consecutive_blocked, 0);
            assert!(lines.iter().any(|l| l.contains("\"event\":\"report_dropped\"")));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn synthetic_fork_in_second_doubt_records_fresh_evidence_before_retrying() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("plan-second-doubt-fork").ok()?;
            let plan_path = tmp.write_plan(
                "fork.yaml",
                "tasks:\n- id: T-1\n  title: Left\n  status: pending\n- id: T-2\n  title: Right\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let mut coord = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::<
                    symbiote_kernel::CapabilityId,
                    symbiote_petri::GuardTag,
                >::new(),
                ForkOnceWorker { reports: std::collections::VecDeque::new() },
                symbiote_runtime::DeterministicEnv::new(),
                symbiote_scheduler::SchedulerPolicy::new(
                    Capacity::const_new::<2>(),
                    symbiote_scheduler::CausalFifoRanker,
                ),
                symbiote_context::ContextStore::<String>::new(),
            );
            drop(
                coord
                    .start_session(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        compiled.workflow().clone(),
                        symbiote_context::Context::empty(),
                        symbiote_petri::GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            // Create and submit the synthetic fork job (JobId 1).
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(symbiote_runtime::TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(symbiote_runtime::TickKind::Progressed));
            // Drain worker's queued reports so we control lifecycle transitions cleanly.
            coord.worker_mut().reports.clear();
            let j1 = symbiote_kernel::JobId::const_new::<1>();
            let old_ev = symbiote_kernel::RetrySafetyEvidence::typed_semantics(
                symbiote_kernel::RetryWitnessId::const_new::<1>(),
            );
            assert!(coord.mark_in_doubt(j1).is_ok());
            assert!(coord.record_retry_evidence(j1, old_ev).is_ok());
            coord
                .worker_mut()
                .reports
                .push_back(symbiote_runtime::WorkerReport::Reconciled { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(symbiote_runtime::TickKind::Progressed));
            assert!(coord.mark_in_doubt(j1).is_ok());

            // In doubt 2, the first synthetic recovery step MUST record fresh evidence (not retry
            // on the stale evidence from doubt 1), and the second step MUST retry on that fresh id.
            let step1 = super::super::execution::step_synthetic_in_doubt_recovery_dyn(
                &mut coord, &compiled,
            )
            .ok()?;
            let fresh_id = match step1 {
                Some(acc)
                    if matches!(
                        acc.payload(),
                        symbiote_kernel::Fact::RetryEvidenceRecorded { job, .. } if *job == j1
                    ) =>
                {
                    acc.id()
                }
                _ => return None,
            };
            let step2 = super::super::execution::step_synthetic_in_doubt_recovery_dyn(
                &mut coord, &compiled,
            )
            .ok()?;
            assert!(matches!(
                step2.as_ref().map(symbiote_event_log::Accepted::payload),
                Some(symbiote_kernel::Fact::JobRetried {
                    superseded,
                    evidence_event,
                    ..
                }) if *superseded == j1 && *evidence_event == fresh_id
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct ForkOnceWorker {
        reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
    }

    impl symbiote_runtime::WorkerPort<String> for ForkOnceWorker {
        fn dispatch(
            &mut self,
            job: symbiote_runtime::DispatchedJob<String>,
        ) -> Result<(), symbiote_runtime::WorkerError> {
            if job.job_id == symbiote_kernel::JobId::const_new::<1>() {
                self.reports.push_back(symbiote_runtime::WorkerReport::Started { job: job.job_id });
                self.reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
                    job: job.job_id,
                    outcome: symbiote_petri::GuardTag::const_new::<1>(),
                    context_delta: Vec::new(),
                    expansion: None,
                });
            }
            Ok(())
        }

        fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.reports.pop_front()
        }

        fn producer_provenance(
            &self,
            _job: &symbiote_runtime::DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        stateless_plan_worker_port_boilerplate!();
    }

    #[test]
    fn covers_execution_job_classification_and_stranded_sorting() {
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{JobId, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("exec-classify-edge").ok()?;
            let policy1 = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);
            let two_roots_yaml = "tasks:\n- id: T-1\n  title: A\n  status: pending\n- id: T-2\n  title: B\n  status: pending\n";
            let fork_path = tmp.write_plan("two-roots-fork.yaml", two_roots_yaml)?;
            let fork_compiled = load_and_compile_plan(&fork_path, PlanFilterMode::Runnable).ok()?;
            let mut fork_coord = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                PassiveBudgetWorker,
                symbiote_runtime::DeterministicEnv::new(),
                policy1,
                ContextStore::<String>::new(),
            );
            drop(
                fork_coord
                    .start_session(
                        SessionId::const_new::<3>(),
                        fork_compiled.workflow().clone(),
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            assert_eq!(
                fork_coord.tick().map(|o| o.kind()),
                Ok(symbiote_runtime::TickKind::Progressed)
            );
            assert_eq!(
                fork_coord.tick().map(|o| o.kind()),
                Ok(symbiote_runtime::TickKind::Progressed)
            );
            assert!(
                super::super::execution::unrecoverable_in_doubt_at_budget(
                    fork_coord.view(),
                    &fork_compiled,
                    policy1,
                )
                .is_none()
            );
            drop(fork_coord.request_cancel(JobId::const_new::<1>()).ok()?);
            drop(fork_coord.mark_in_doubt(JobId::const_new::<1>()).ok()?);
            drop(super::super::execution::classify_admitted_jobs(
                fork_coord.view(),
                &fork_compiled,
            ));
            assert!(
                super::super::execution::unrecoverable_in_doubt_at_budget(
                    fork_coord.view(),
                    &fork_compiled,
                    policy1,
                )
                .is_some()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_execution_stranded_job_sorting_and_idle_terminal_view() {
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{ExecutionState, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_scheduler::{CausalFifoRanker, SchedulerPolicy};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("exec-sort-edge").ok()?;
            let two_roots_yaml = "tasks:\n- id: T-1\n  title: A\n  status: pending\n- id: T-2\n  title: B\n  status: pending\n";
            let fork_path = tmp.write_plan("two-roots-sort.yaml", two_roots_yaml)?;
            let fork_compiled = load_and_compile_plan(&fork_path, PlanFilterMode::Runnable).ok()?;
            let policy2 = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
            let mut two_coord = symbiote_runtime::Coordinator::new(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                ForkOnceWorker { reports: std::collections::VecDeque::new() },
                symbiote_runtime::DeterministicEnv::new(),
                policy2,
                ContextStore::<String>::new(),
            );
            drop(
                two_coord
                    .start_session(
                        SessionId::const_new::<4>(),
                        fork_compiled.workflow().clone(),
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            for _ in 0..8 {
                assert_eq!(
                    two_coord.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::Progressed)
                );
            }
            let two_stop = super::super::classify_budget_stop(
                two_coord.view(),
                &fork_compiled,
                policy2,
                crate::plan_runner::execution::StatePersistenceMode::Durable,
                &crate::plan_runner::execution::LoopProgress::default(),
            );
            assert!(matches!(
                two_stop,
                super::super::BudgetStopDisposition::Stranded(ref list)
                    if list.len() == 2 && list[0].job_id < list[1].job_id
            ));

            let empty_view_state = ExecutionState::new();
            assert!(matches!(
                super::super::execution::classify_terminal_view(empty_view_state.view()),
                Some(super::super::execution::TerminalViewOutcome::Halted(HaltKind::Idle))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn decodes_v0_through_current_fixtures_and_fails_closed_on_future_invalid_and_omitted_versioned_capacity()
     {
        use symbiote_runtime::{FormatVersion, PersistedArtifactKind};

        let p = Path::new("plan_bindings.json");
        let v0 = super::super::decode_plan_bindings_bytes(
            include_bytes!("../fixtures/plan_bindings_v0.json"),
            p,
        );
        assert!(v0.is_ok());
        if let Ok(b) = v0 {
            assert_eq!(b.format_version, FormatVersion::LEGACY_V0);
            assert_eq!(b.run_config.capacity(), Capacity::const_new::<1>());
            assert!(matches!(b.run_config, super::super::PersistedRunConfig::Legacy(_)));
        }

        for (raw, expected_ver) in [
            (include_bytes!("../fixtures/plan_bindings_v1.json").as_slice(), FormatVersion::V1),
            (include_bytes!("../fixtures/plan_bindings_v2.json").as_slice(), FormatVersion::V2),
            (
                include_bytes!("../fixtures/plan_bindings_v3.json").as_slice(),
                FormatVersion::CURRENT,
            ),
        ] {
            let decoded = super::super::decode_plan_bindings_bytes(raw, p);
            assert!(decoded.is_ok());
            if let Ok(b) = decoded {
                assert_eq!(b.format_version, expected_ver);
                assert_eq!(b.run_config.capacity(), Capacity::const_new::<2>());
                assert!(matches!(
                    b.run_config,
                    super::super::PersistedRunConfig::Typed(super::super::SessionRunConfig {
                        provider: CliProviderChoice::Agy,
                        model: None,
                        ..
                    })
                ));
            }
        }

        // Invalid typed SessionRunConfig fields (provider, model, base_dir, filter) fail closed.
        for bad_typed in [
            br#"{"format_version":2,"filter":"runnable","provider":"openresponses","base_dir":"/tmp","capacity":2,"bindings":[]}"#.as_slice(),
            br#"{"format_version":2,"filter":"runnable","provider":"","base_dir":"/tmp","capacity":2,"bindings":[]}"#.as_slice(),
            br#"{"format_version":2,"filter":"runnable","provider":"agy","model":"","base_dir":"/tmp","capacity":2,"bindings":[]}"#.as_slice(),
            br#"{"format_version":2,"filter":"runnable","provider":"agy","model":"bad model","base_dir":"/tmp","capacity":2,"bindings":[]}"#.as_slice(),
            br#"{"format_version":2,"filter":"runnable","provider":"agy","base_dir":"","capacity":2,"bindings":[]}"#.as_slice(),
            br#"{"format_version":2,"filter":"bogus","provider":"agy","base_dir":"/tmp","capacity":2,"bindings":[]}"#.as_slice(),
        ] {
            assert!(matches!(
                super::super::decode_plan_bindings_bytes(bad_typed, p),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
        }

        for (raw, expected) in [
            (include_bytes!("../fixtures/plan_bindings_v4_unsupported.json").as_slice(), 4u64),
            (include_bytes!("../fixtures/plan_bindings_v99_unsupported.json").as_slice(), 99u64),
        ] {
            assert!(matches!(
                super::super::decode_plan_bindings_bytes(raw, p),
                Err(AppError::UnsupportedFormatVersion(err))
                    if err.artifact() == PersistedArtifactKind::PlanBindings
                        && err.found() == expected
                        && err.max_supported() == FormatVersion::CURRENT
            ));
        }

        for bad in [
            br#"{"format_version":-1,"filter":"runnable","bindings":[]}"#.as_slice(),
            br#"{"format_version":null,"filter":"runnable","bindings":[]}"#.as_slice(),
            br#"{"format_version":"1","filter":"runnable","bindings":[]}"#.as_slice(),
            br#"{"format_version":1,"format_version":1,"filter":"runnable","bindings":[]}"#
                .as_slice(),
        ] {
            assert!(matches!(
                super::super::decode_plan_bindings_bytes(bad, p),
                Err(AppError::InvalidConfig { field: "format_version", .. })
            ));
        }

        let current = FormatVersion::CURRENT.as_u8();
        let current_missing_cap =
            format!(r#"{{"format_version":{current},"filter":"runnable","bindings":[]}}"#);
        let current_high_cap = format!(
            r#"{{"format_version":{current},"filter":"runnable","capacity":65,"bindings":[]}}"#
        );
        for missing_or_high_cap in [
            br#"{"format_version":1,"filter":"runnable","bindings":[]}"#.as_slice(),
            br#"{"format_version":2,"filter":"runnable","bindings":[]}"#.as_slice(),
            br#"{"format_version":2,"filter":"runnable","capacity":65,"bindings":[]}"#.as_slice(),
            current_missing_cap.as_bytes(),
            current_high_cap.as_bytes(),
        ] {
            assert!(matches!(
                super::super::decode_plan_bindings_bytes(missing_or_high_cap, p),
                Err(AppError::InvalidConfig { field: "capacity", .. })
            ));
        }

        assert!(matches!(
            super::super::decode_plan_bindings_bytes(b"{corrupt", p),
            Err(AppError::InvalidConfig { field: "state_dir", .. })
        ));
    }

    #[test]
    fn load_persisted_status_plan_fails_closed_on_future_corrupt_and_unreadable_bindings() {
        use symbiote_runtime::{FormatVersion, PersistedArtifactKind};

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("status-plan-fv").ok()?;
            let dir = &tmp.path;

            // A missing file fails closed once a session has started, and returns the
            // legacy default (capacity 1, zero synthetic steps) before that.
            assert!(matches!(
                super::super::load_persisted_status_plan(dir),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            let unstarted = symbiote_kernel::ExecutionState::new();
            let default_plan = super::super::load_status_plan(dir, unstarted.view()).ok()?;
            assert_eq!(default_plan.capacity(), Capacity::const_new::<1>());
            assert!(!default_plan.is_synthetic_step(
                symbiote_kernel::ROOT_SCOPE_ID,
                symbiote_petri::TransitionId::const_new::<1>(),
                symbiote_kernel::CapabilityId::const_new::<1>(),
            ));

            // Unsupported future versions fail closed instead of silently downgrading.
            let path = dir.join("plan_bindings.json");
            fs::write(&path, include_bytes!("../fixtures/plan_bindings_v4_unsupported.json"))
                .ok()?;
            assert!(matches!(
                super::super::load_persisted_status_plan(dir),
                Err(AppError::UnsupportedFormatVersion(err))
                    if err.artifact() == PersistedArtifactKind::PlanBindings
                        && err.found() == 4
                        && err.max_supported() == FormatVersion::CURRENT
            ));

            // Malformed format_version and truncated/corrupt JSON fail closed.
            fs::write(&path, br#"{"format_version":-1,"filter":"runnable","bindings":[]}"#).ok()?;
            assert!(matches!(
                super::super::load_persisted_status_plan(dir),
                Err(AppError::InvalidConfig { field: "format_version", .. })
            ));
            fs::write(&path, br#"{"format_version":2,"filter":"runnable""#).ok()?;
            assert!(matches!(
                super::super::load_persisted_status_plan(dir),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            fs::write(&path, br#"{"format_version":2,"filter":"runnable","bindings":[]}"#).ok()?;
            assert!(matches!(
                super::super::load_persisted_status_plan(dir),
                Err(AppError::InvalidConfig { field: "capacity", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn resume_fails_closed_on_zero_byte_event_log_via_shared_witness() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("empty-ev-log").ok()?;
            let plan_path = tmp
                .write_plan("solo.yaml", "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n")?;
            let empty_state_dir = tmp.state_dir("state")?;
            fs::create_dir_all(empty_state_dir.as_str()).ok()?;
            fs::write(
                Path::new(empty_state_dir.as_str()).join(symbiote_runtime::EVENT_LOG_FILE_NAME),
                b"",
            )
            .ok()?;
            let empty_resume = RunPlanOptions {
                state_dir: Some(empty_state_dir),
                resume: ResumeMode::Resume,
                ..base_options(plan_path)
            };
            assert!(matches!(
                execute_plan_with_spawner(
                    &empty_resume,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "state_dir", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn rewrite_last_context_line_with_v3_digest(
        orig_ctx: &str,
        replacement_items: Value,
    ) -> Option<String> {
        let mut lines: Vec<String> = orig_ctx.lines().map(ToOwned::to_owned).collect();
        let prev_tip = if lines.len() >= 2 {
            let prev = &lines[lines.len() - 2];
            let marker = ",\"line_digest\":\"sha256:";
            let start = prev.find(marker)? + marker.len();
            prev.get(start..start + 64)?.to_owned()
        } else {
            "0".repeat(64)
        };
        let last_line = lines.last_mut()?;
        let mut entry: Value = serde_json::from_str(last_line).ok()?;
        entry["context"] = replacement_items;
        if let Some(obj) = entry.as_object_mut() {
            drop(obj.remove("line_digest"));
        }
        let raw_body = serde_json::to_string(&entry).ok()?;
        let prefix = raw_body.strip_suffix('}')?;
        let chained_input = format!("{prev_tip}\n{prefix}");
        let hex = symbiote_kernel::sha256_hex(chained_input.as_bytes());
        *last_line = format!("{prefix},\"line_digest\":\"sha256:{hex}\"}}");
        Some(format!("{}\n", lines.join("\n")))
    }

    #[test]
    fn shared_validated_resume_state_witness_matches_status_and_resume_on_context_damage() {
        use super::super::SessionMutationAction;
        use symbiote_runtime::CONTEXT_LOG_FILE_NAME;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("shared-validated-resume").ok()?;
            let plan_path = tmp.write_plan(
                "seq.yaml",
                "tasks:\n- id: T-1\n  title: First\n  status: pending\n- id: T-2\n  title: Second\n  status: pending\n  depends_on:\n  - T-1\n",
            )?;
            let run_resume = |opts: &RunPlanOptions| {
                execute_plan_with_spawner(
                    opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                )
            };

            let state_dir = tmp.state_dir("paused")?;
            let fresh = RunPlanOptions {
                state_dir: Some(state_dir.clone()),
                max_ticks: MaxTicks::const_new::<4>(),
                ..base_options(plan_path)
            };
            let mut f1 = FakeProcessRunner::new();
            f1.push_stdout(agy_ok("step-1"));
            assert_eq!(
                execute_plan_with_spawner(&fresh, ThreadedProcessSpawner::new(f1), sleep, |_| {}),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<4>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );

            let intact = super::super::load_validated_resume_state_readonly(&state_dir).ok()?;
            assert_eq!(intact.context_status(), crate::status::ContextRecoveryStatus::Verified);
            assert_eq!(intact.context_warning(), None);
            assert_eq!(
                (intact.event_log_tail_health(), intact.context_log_tail_health()),
                (
                    crate::status::EventLogTailHealth::Clean,
                    crate::status::ContextLogTailHealth::Clean,
                )
            );
            assert!(intact.verified_contexts().is_some());
            assert_eq!(intact.require_intact_session(SessionMutationAction::Resume), Ok(()));
            assert!(intact.state().view().session_id().is_some());

            let ctx_path = Path::new(state_dir.as_str()).join(CONTEXT_LOG_FILE_NAME);
            let orig_ctx = fs::read_to_string(&ctx_path).ok()?;
            let resume_opts = RunPlanOptions {
                resume: ResumeMode::Resume,
                max_ticks: MaxTicks::const_new::<32>(),
                ..fresh
            };

            let rewritten = rewrite_last_context_line_with_v3_digest(
                &orig_ctx,
                serde_json::json!(["tampered-non-monotonic"]),
            )?;
            fs::write(&ctx_path, rewritten).ok()?;

            let non_mono = super::super::load_validated_resume_state_readonly(&state_dir).ok()?;
            assert_eq!(
                non_mono.context_status(),
                crate::status::ContextRecoveryStatus::Unavailable
            );
            assert!(non_mono.verified_contexts().is_none());
            assert!(non_mono.context_warning().is_some());
            assert!(matches!(
                non_mono.require_intact_session(SessionMutationAction::Resume),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(
                    symbiote_kernel::KernelError::JobOutputNotMonotonic { .. }
                )))
            ));
            let is_corrupt = || {
                crate::status::inspect_session_status(&state_dir).ok().map(|s| s.disposition)
                    == Some(crate::status::StatusDisposition::Corrupt)
            };
            assert!(is_corrupt());
            assert!(matches!(
                run_resume(&resume_opts),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(
                    symbiote_kernel::KernelError::JobOutputNotMonotonic { .. }
                )))
            ));

            fs::remove_file(&ctx_path).ok()?;
            assert!(is_corrupt());
            assert!(matches!(
                run_resume(&resume_opts),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::IncompleteContextRecovery(
                    _
                )))
            ));

            fs::write(&ctx_path, b"not-json\n").ok()?;
            assert!(is_corrupt());
            assert!(matches!(
                run_resume(&resume_opts),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn plain_resume_restores_persisted_capacity_and_explicit_mismatch_or_over_max_fails_closed() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-persisted-cap").ok()?;
            let plan_path = tmp.write_plan(
                "two.yaml",
                "tasks:\n- id: T-1\n  title: First\n  status: pending\n- id: T-2\n  title: Second\n  status: pending\n",
            )?;

            // Explicit capacity exceeding MAX_PLAN_CAPACITY fails closed before execution.
            let mut over_max = base_options(plan_path.clone());
            over_max.capacity = PlanCapacity::Explicit(Capacity::const_new::<65>());
            assert!(matches!(
                execute_plan_with_spawner(
                    &over_max,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "capacity", .. })
            ));

            // Fresh workspace-write run at capacity 1 on parallel tasks sharing a dir is admitted,
            // and plain --resume (PlanCapacity::Default) restores capacity 1 without triggering a
            // false capacity-2 workdir collision, reporting summary.capacity == 1.
            let state_dir = tmp.state_dir("state-cap1")?;
            let mut fresh = base_options(plan_path.clone());
            fresh.worker_mode = CliExecutionMode::WorkspaceWrite;
            fresh.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());
            fresh.state_dir = Some(state_dir.clone());
            fresh.max_ticks = MaxTicks::const_new::<3>();
            let mut f1 = FakeProcessRunner::new();
            f1.push_stdout(agy_ok("one"));
            assert_eq!(
                execute_plan_with_spawner(
                    &fresh,
                    ThreadedProcessSpawner::new(f1),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<3>(),
                    resumability: BudgetStopResumability::Resumable,
                })
            );

            // Explicit --resume --capacity 3 disagrees with persisted capacity 1 -> fails closed!
            let mut bad_resume = fresh.clone();
            bad_resume.resume = ResumeMode::Resume;
            bad_resume.capacity = PlanCapacity::Explicit(Capacity::const_new::<3>());
            bad_resume.max_ticks = MaxTicks::const_new::<64>();
            assert!(matches!(
                execute_plan_with_spawner(
                    &bad_resume,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "capacity", .. })
            ));

            // Plain --resume (PlanCapacity::Default) restores persisted capacity 1 and completes!
            let mut plain_resume = fresh;
            plain_resume.resume = ResumeMode::Resume;
            plain_resume.capacity = PlanCapacity::Default;
            plain_resume.max_ticks = MaxTicks::const_new::<64>();
            let mut f2 = FakeProcessRunner::new();
            f2.push_stdout(agy_ok("one"));
            f2.push_stdout(agy_ok("two"));
            let out = execute_plan_with_spawner(
                &plain_resume,
                ThreadedProcessSpawner::new(f2),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(
                out,
                PlanExecutionOutput::Executed(summary) if summary.capacity == Capacity::const_new::<1>()
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod validate_concurrent_write_workdirs {
    use super::*;

    #[test]
    fn rejects_concurrent_writable_overlap_on_default_dot_side_and_filtered_plans() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("workdir-conflict").ok()?;
            let wt_a = tmp.path.join("wt-a");
            let wt_b = tmp.path.join("wt-b");
            fs::create_dir(&wt_a).ok()?;
            fs::create_dir(&wt_b).ok()?;
            let canon_parent = fs::canonicalize(&tmp.path).ok()?;
            let canon_parent_str = canon_parent.to_str()?;

            let parallel_path = tmp.write_plan(
                "parallel.yaml",
                "tasks:\n- id: T-A\n  title: A\n  status: pending\n- id: T-B\n  title: B\n  status: pending\n",
            )?;
            let parallel_compiled =
                load_and_compile_plan(&parallel_path, PlanFilterMode::Runnable).ok()?;
            let (_, parallel_steps) =
                build_plan_router(&parallel_path, &parallel_compiled, ExecutionMode::Execute)
                    .ok()?;

            let err = validate_concurrent_write_workdirs(
                parallel_steps.as_slice(),
                CliExecutionMode::WorkspaceWrite,
                Capacity::const_new::<2>(),
            );
            assert!(matches!(
                err,
                Err(AppError::InvalidConfig { field: "working_dir", ref detail })
                    if detail.contains("T-A")
                        && detail.contains("T-B")
                        && detail.contains(canon_parent_str)
            ));
            assert!(
                validate_concurrent_write_workdirs(
                    parallel_steps.as_slice(),
                    CliExecutionMode::ReadOnly,
                    Capacity::const_new::<2>(),
                )
                .is_ok()
            );
            assert!(
                validate_concurrent_write_workdirs(
                    parallel_steps.as_slice(),
                    CliExecutionMode::WorkspaceWrite,
                    Capacity::const_new::<1>(),
                )
                .is_ok()
            );

            let dot_path = tmp.write_plan(
                "dot-overlap.yaml",
                "tasks:\n- id: T-OMIT\n  title: Omit\n  status: pending\n- id: T-DOT\n  title: Dot\n  status: pending\n  git_worktree_path: .\n",
            )?;
            let dot_compiled = load_and_compile_plan(&dot_path, PlanFilterMode::Runnable).ok()?;
            let (_, dot_steps) =
                build_plan_router(&dot_path, &dot_compiled, ExecutionMode::Execute).ok()?;
            assert!(matches!(
                validate_concurrent_write_workdirs(
                    dot_steps.as_slice(),
                    CliExecutionMode::WorkspaceWrite,
                    Capacity::const_new::<2>(),
                ),
                Err(AppError::InvalidConfig { field: "working_dir", ref detail })
                    if detail.contains("T-OMIT") && detail.contains("T-DOT")
            ));

            let side_path = tmp.write_plan(
                "side-collision.yaml",
                "tasks:\n- id: T-A\n  title: A\n  status: pending\n  git_worktree_path: wt-a\n- id: T-B\n  title: B\n  status: pending\n  git_worktree_path: wt-b\n- id: T-C\n  title: C\n  status: pending\n  git_worktree_path: wt-b\n  depends_on:\n  - T-A\n",
            )?;
            let side_compiled = load_and_compile_plan(&side_path, PlanFilterMode::Runnable).ok()?;
            let (_, side_steps) =
                build_plan_router(&side_path, &side_compiled, ExecutionMode::Execute).ok()?;
            assert!(matches!(
                validate_concurrent_write_workdirs(
                    side_steps.as_slice(),
                    CliExecutionMode::WorkspaceWrite,
                    Capacity::const_new::<2>(),
                ),
                Err(AppError::InvalidConfig { field: "working_dir", ref detail })
                    if detail.contains("T-B") && detail.contains("T-C")
            ));

            let filtered_path = tmp.write_plan(
                "filtered-completed.yaml",
                "tasks:\n- id: T-DONE\n  title: Done\n  status: completed\n- id: T-1\n  title: One\n  status: pending\n- id: T-2\n  title: Two\n  status: pending\n  depends_on:\n  - T-DONE\n",
            )?;
            let filtered_compiled =
                load_and_compile_plan(&filtered_path, PlanFilterMode::Runnable).ok()?;
            let (_, filtered_steps) =
                build_plan_router(&filtered_path, &filtered_compiled, ExecutionMode::Execute)
                    .ok()?;
            assert!(matches!(
                validate_concurrent_write_workdirs(
                    filtered_steps.as_slice(),
                    CliExecutionMode::WorkspaceWrite,
                    Capacity::const_new::<2>(),
                ),
                Err(AppError::InvalidConfig { field: "working_dir", ref detail })
                    if detail.contains("T-1") && detail.contains("T-2")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn allows_transitive_ordered_and_isolated_worktrees_under_workspace_write() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("workdir-ordered").ok()?;
            fs::create_dir(tmp.path.join("wt-a")).ok()?;
            fs::create_dir(tmp.path.join("wt-b")).ok()?;

            let ordered_path = tmp.write_plan(
                "ordered.yaml",
                "tasks:\n- id: T-LAST\n  title: Last\n  status: pending\n  depends_on:\n  - T-MID\n- id: T-MID\n  title: Mid\n  status: pending\n  git_worktree_path: wt-a\n  depends_on:\n  - T-FIRST\n- id: T-FIRST\n  title: First\n  status: pending\n",
            )?;
            let ordered_compiled =
                load_and_compile_plan(&ordered_path, PlanFilterMode::Runnable).ok()?;
            let (_, ordered_steps) =
                build_plan_router(&ordered_path, &ordered_compiled, ExecutionMode::Execute).ok()?;
            assert!(
                validate_concurrent_write_workdirs(
                    ordered_steps.as_slice(),
                    CliExecutionMode::WorkspaceWrite,
                    Capacity::const_new::<4>(),
                )
                .is_ok()
            );

            let fwd_path = tmp.write_plan(
                "forward.yaml",
                "tasks:\n- id: T-1\n  title: One\n  status: pending\n- id: T-2\n  title: Two\n  status: pending\n  depends_on:\n  - T-1\n",
            )?;
            let fwd_compiled = load_and_compile_plan(&fwd_path, PlanFilterMode::Runnable).ok()?;
            let (_, fwd_steps) =
                build_plan_router(&fwd_path, &fwd_compiled, ExecutionMode::Execute).ok()?;
            assert!(
                validate_concurrent_write_workdirs(
                    fwd_steps.as_slice(),
                    CliExecutionMode::WorkspaceWrite,
                    Capacity::const_new::<2>(),
                )
                .is_ok()
            );

            let iso_path = tmp.write_plan(
                "isolated.yaml",
                "tasks:\n- id: T-1\n  title: One\n  status: pending\n  git_worktree_path: wt-a\n- id: T-2\n  title: Two\n  status: pending\n  git_worktree_path: wt-b\n",
            )?;
            let iso_compiled = load_and_compile_plan(&iso_path, PlanFilterMode::Runnable).ok()?;
            let (_, iso_steps) =
                build_plan_router(&iso_path, &iso_compiled, ExecutionMode::Execute).ok()?;
            assert!(
                validate_concurrent_write_workdirs(
                    iso_steps.as_slice(),
                    CliExecutionMode::WorkspaceWrite,
                    Capacity::const_new::<2>(),
                )
                .is_ok()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod worktree_provenance {
    use std::collections::BTreeMap;

    use symbiote_kernel::{Fact, FailureKind, JobId, ROOT_SCOPE_ID, ScopeInstanceId};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{InMemoryArtifactStore, TickMode};

    use super::*;

    fn write_synthetic_git_head(dir: &Path, oid: &str) -> Option<()> {
        let git_dir = dir.join(".git");
        fs::create_dir_all(git_dir.join("refs/heads")).ok()?;
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").ok()?;
        fs::write(git_dir.join("refs/heads/main"), format!("{oid}\n")).ok()?;
        Some(())
    }

    type TestTrackerCoordinator = symbiote_runtime::Coordinator<
        String,
        symbiote_runtime::InMemoryEventLogStore,
        symbiote_atlas::InMemoryPatternCatalog<
            symbiote_kernel::CapabilityId,
            symbiote_petri::GuardTag,
        >,
        symbiote_adapter_cli::ConcurrentCliWorkerPort<
            ThreadedProcessSpawner<FakeProcessRunner>,
            Arc<symbiote_runtime::ManualClock>,
        >,
        symbiote_runtime::DeterministicEnv,
        symbiote_scheduler::CausalFifoRanker,
        symbiote_runtime::NoopContextSink,
        InMemoryArtifactStore,
    >;

    fn build_workflow_coordinator(
        workflow: symbiote_petri::WorkflowNet<
            symbiote_kernel::CapabilityId,
            symbiote_petri::GuardTag,
        >,
        ticks: usize,
    ) -> Option<TestTrackerCoordinator> {
        let mut coord = symbiote_runtime::Coordinator::new(
            symbiote_runtime::InMemoryEventLogStore::new(),
            symbiote_atlas::InMemoryPatternCatalog::new(),
            symbiote_adapter_cli::ConcurrentCliWorkerPort::with_clock(
                crate::session::build_cli_provider_config(
                    symbiote_adapter_cli::CliProviderKind::Codex,
                    None,
                    CliExecutionMode::ReadOnly,
                    &crate::cli::CliEnvPassthrough::empty(),
                ),
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                Arc::new(symbiote_runtime::ManualClock::new()),
                Vec::new(),
            ),
            symbiote_runtime::DeterministicEnv::new(),
            symbiote_scheduler::SchedulerPolicy::new(
                Capacity::const_new::<1>(),
                symbiote_scheduler::CausalFifoRanker,
            ),
            symbiote_context::ContextStore::new(),
        );
        drop(
            coord
                .start_session(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    workflow,
                    symbiote_context::Context::try_new(vec!["goal".to_owned()]).ok()?,
                    symbiote_petri::GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        for _ in 0..ticks {
            drop(coord.tick().ok()?);
        }
        Some(coord)
    }

    #[test]
    fn tracker_records_started_and_completed_spans_and_loads_active_starts_on_resume() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("wt-tracker").ok()?;
            let wt_dir = tmp.path.join("wt");
            let state_dir = tmp.path.join("state");
            fs::create_dir_all(&wt_dir).ok()?;
            fs::create_dir_all(&state_dir).ok()?;
            let c1 = "1".repeat(40);
            let c2 = "2".repeat(40);
            write_synthetic_git_head(&wt_dir, &c1)?;

            let plan_path = tmp.write_plan(
                "plan.yaml",
                "tasks:\n- id: T-1\n  title: Git task\n  status: pending\n  git_worktree_path: wt\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps) =
                build_plan_router(&plan_path, &compiled, ExecutionMode::Execute).ok()?;
            let coord = build_workflow_coordinator(compiled.workflow().clone(), 1)?;

            let mut artifacts = InMemoryArtifactStore::new();
            let j1 = JobId::const_new::<1>();
            let submit = Fact::JobSubmitted {
                job: j1,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumed_guidance_count: None,
                causes: vec![],
            };
            let mut tracker = super::super::execution::WorktreeProvenanceTracker::new(
                &state_dir,
                &mut artifacts,
                steps.as_slice(),
                BTreeMap::new(),
            );
            tracker.prepare_for_tick(coord.view(), *coord.policy(), TickMode::DrainOnly);
            tracker.prepare_for_tick(coord.view(), *coord.policy(), TickMode::Normal);
            tracker.on_progressed_fact(coord.view(), &submit).ok()?;
            tracker
                .on_progressed_fact(coord.view(), &Fact::JobRunning { job: j1, causes: vec![] })
                .ok()?;
            drop(tracker);

            let restored = super::super::execution::active_worktree_starts(
                &crate::provenance::DurableProvenanceIndex::load(&state_dir).ok()?,
                &artifacts,
            );
            assert_eq!(
                restored.get(&j1).map(crate::provenance::GitCommitOid::as_str),
                Some(c1.as_str())
            );

            write_synthetic_git_head(&wt_dir, &c2)?;
            let mut lost = super::super::execution::WorktreeProvenanceTracker::new(
                &state_dir,
                &mut artifacts,
                steps.as_slice(),
                restored.clone(),
            );
            lost.on_progressed_fact(coord.view(), &Fact::JobInDoubt { job: j1, causes: vec![] })
                .ok()?;
            drop(lost);
            let still_open = super::super::execution::active_worktree_starts(
                &crate::provenance::DurableProvenanceIndex::load(&state_dir).ok()?,
                &artifacts,
            );
            assert_eq!(still_open, restored, "an earlier program may still commit");

            let mut resumed = super::super::execution::WorktreeProvenanceTracker::new(
                &state_dir,
                &mut artifacts,
                steps.as_slice(),
                restored,
            );
            resumed
                .on_progressed_fact(
                    coord.view(),
                    &Fact::JobFailed {
                        job: j1,
                        reason: FailureKind::CapabilityError,
                        causes: vec![],
                    },
                )
                .ok()?;
            resumed.on_progressed_fact(coord.view(), &submit).ok()?;
            resumed
                .on_progressed_fact(coord.view(), &Fact::JobCancelled { job: j1, causes: vec![] })
                .ok()?;
            resumed.on_progressed_fact(coord.view(), &submit).ok()?;
            fs::remove_dir_all(wt_dir.join(".git")).ok()?;
            resumed
                .on_progressed_fact(coord.view(), &Fact::JobCancelled { job: j1, causes: vec![] })
                .ok()?;
            drop(resumed);

            let after = super::super::execution::active_worktree_starts(
                &crate::provenance::DurableProvenanceIndex::load(&state_dir).ok()?,
                &artifacts,
            );
            assert_eq!(after.len(), 1);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn tracker_propagates_provenance_persistence_errors() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("wt-tracker-err").ok()?;
            let wt_dir = tmp.path.join("wt");
            let bad_state = tmp.path.join("bad-state");
            fs::create_dir_all(&wt_dir).ok()?;
            fs::create_dir_all(bad_state.join("provenance.jsonl")).ok()?;
            let c1 = "1".repeat(40);
            write_synthetic_git_head(&wt_dir, &c1)?;
            let plan_path = tmp.write_plan(
                "plan.yaml",
                "tasks:\n- id: T-1\n  title: Git task\n  status: pending\n  git_worktree_path: wt\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps) =
                build_plan_router(&plan_path, &compiled, ExecutionMode::Execute).ok()?;
            let coord = build_workflow_coordinator(compiled.workflow().clone(), 1)?;
            let mut artifacts = InMemoryArtifactStore::new();
            let j1 = JobId::const_new::<1>();
            let oid = crate::provenance::GitCommitOid::try_new(c1).ok()?;
            let submit = Fact::JobSubmitted {
                job: j1,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumed_guidance_count: None,
                causes: vec![],
            };
            let mut fail_tracker = super::super::execution::WorktreeProvenanceTracker::new(
                &bad_state,
                &mut artifacts,
                steps.as_slice(),
                BTreeMap::from([(j1, oid)]),
            );
            assert!(
                super::super::execution::WorktreeProvenanceTracker::on_progressed_fact_opt(
                    Some(&mut fail_tracker),
                    coord.view(),
                    &submit,
                )
                .is_err()
            );
            assert!(
                fail_tracker
                    .on_progressed_fact(
                        coord.view(),
                        &Fact::JobCancelled { job: j1, causes: vec![] },
                    )
                    .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn tracker_ignores_child_scope_and_unknown_jobs() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("wt-child").ok()?;
            let state_dir = tmp.path.join("state");
            fs::create_dir_all(&state_dir).ok()?;
            let plan_path = tmp.write_plan(
                "plan.yaml",
                "tasks:\n- id: T-1\n  title: Git task\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let (_, steps) =
                build_plan_router(&plan_path, &compiled, ExecutionMode::Execute).ok()?;
            let mut artifacts = InMemoryArtifactStore::new();

            let p1 = symbiote_petri::PlaceId::const_new::<1>();
            let p2 = symbiote_petri::PlaceId::const_new::<2>();
            let child_tr = symbiote_petri::Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![symbiote_petri::InputPort::dependency(p1, None)],
                vec![p2],
                symbiote_kernel::CapabilityId::const_new::<1001>(),
            )
            .ok()?;
            let child_wf = symbiote_petri::WorkflowNet::try_new(
                symbiote_petri::PetriNet::try_new(vec![p1, p2], vec![child_tr]).ok()?,
                p1,
                p2,
                Vec::new(),
            )
            .ok()?;
            let comp_tr = symbiote_petri::Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![symbiote_petri::InputPort::dependency(p1, None)],
                vec![p2],
                child_wf,
            )
            .ok()?;
            let root_wf = symbiote_petri::WorkflowNet::try_new(
                symbiote_petri::PetriNet::try_new(vec![p1, p2], vec![comp_tr]).ok()?,
                p1,
                p2,
                Vec::new(),
            )
            .ok()?;
            let comp_coord = build_workflow_coordinator(root_wf, 2)?;
            let child_job = JobId::const_new::<1>();
            assert_ne!(comp_coord.view().job(child_job)?.scope, ROOT_SCOPE_ID);

            let unknown_job = JobId::const_new::<99>();
            let mut preloaded = BTreeMap::new();
            let c1 = crate::provenance::GitCommitOid::try_new("1".repeat(40)).ok()?;
            drop(preloaded.insert(unknown_job, c1));

            let mut child_tracker = super::super::execution::WorktreeProvenanceTracker::new(
                &state_dir,
                &mut artifacts,
                steps.as_slice(),
                preloaded,
            );
            child_tracker.prepare_for_tick(
                comp_coord.view(),
                *comp_coord.policy(),
                TickMode::Normal,
            );
            child_tracker
                .on_progressed_fact(
                    comp_coord.view(),
                    &Fact::JobSubmitted {
                        job: unknown_job,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                        causes: vec![],
                    },
                )
                .ok()?;
            child_tracker
                .on_progressed_fact(
                    comp_coord.view(),
                    &Fact::JobCancelled { job: unknown_job, causes: vec![] },
                )
                .ok()?;
            drop(child_tracker);
            let _ = ScopeInstanceId::const_new::<2>();
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn durable_run_plan_and_resume_record_worktree_commit_spans_for_sym_status() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("wt-run-plan").ok()?;
            let wt_dir = tmp.path.join("wt");
            let state_path = tmp.path.join("state");
            fs::create_dir_all(&wt_dir).ok()?;
            let c1 = "a".repeat(40);
            let c2 = "b".repeat(40);
            write_synthetic_git_head(&wt_dir, &c1)?;

            let plan_path = tmp.write_plan(
                "plan.yaml",
                "tasks:\n- id: T-1\n  title: First\n  status: pending\n  git_worktree_path: wt\n- id: T-2\n  title: Second\n  status: pending\n  depends_on:\n  - T-1\n  git_worktree_path: wt\n",
            )?;
            let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
            let mut opts = base_options(plan_path);
            opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());
            opts.state_dir = Some(state_dir.clone());
            opts.max_ticks = MaxTicks::const_new::<3>();

            let mut runner1 = FakeProcessRunner::new();
            runner1.push_stdout(agy_ok("t1-done"));
            let res1 = execute_plan_with_spawner_and_clock(
                &opts,
                ThreadedProcessSpawner::new(runner1),
                Arc::new(symbiote_runtime::ManualClock::new()),
                std::thread::sleep,
                |_| {},
            );
            assert!(matches!(res1, Err(AppError::TickBudgetExceeded { .. })));

            // Advance worktree HEAD before T-2 runs on resume.
            write_synthetic_git_head(&wt_dir, &c2)?;
            opts.resume = ResumeMode::Resume;
            opts.max_ticks = MaxTicks::const_new::<64>();
            let mut runner2 = FakeProcessRunner::new();
            runner2.push_stdout(agy_ok("t2-done"));
            let res2 = execute_plan_with_spawner_and_clock(
                &opts,
                ThreadedProcessSpawner::new(runner2),
                Arc::new(symbiote_runtime::ManualClock::new()),
                std::thread::sleep,
                |_| {},
            )
            .ok()?;
            assert!(matches!(res2, PlanExecutionOutput::Executed(_)));

            let status = crate::status::inspect_session_status(&state_dir).ok()?;
            assert_eq!(status.disposition, crate::status::StatusDisposition::Completed);
            assert_eq!(status.jobs.len(), 2);
            assert!(matches!(
                &status.jobs[0].worktree_commits,
                crate::provenance::WorktreeCommitProvenance::Resolved { span, .. }
                    if span.start_commit.as_str() == c1 && span.end_commit.as_ref().map(crate::provenance::GitCommitOid::as_str) == Some(c1.as_str())
            ));
            assert!(matches!(
                &status.jobs[1].worktree_commits,
                crate::provenance::WorktreeCommitProvenance::Resolved { span, .. }
                    if span.start_commit.as_str() == c2 && span.end_commit.as_ref().map(crate::provenance::GitCommitOid::as_str) == Some(c2.as_str())
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn active_worktree_starts_skips_completed_and_missing_artifacts() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("wt-active-starts-filter").ok()?;
            let state_dir = tmp.path.join("state");
            fs::create_dir_all(&state_dir).ok()?;
            let persistence = symbiote_runtime::SessionPersistence::open(&state_dir).ok()?;
            let mut artifacts = persistence.open_artifact_store().ok()?;
            let c1 = crate::provenance::GitCommitOid::try_new("1".repeat(40)).ok()?;
            let c2 = crate::provenance::GitCommitOid::try_new("2".repeat(40)).ok()?;
            let c3 = crate::provenance::GitCommitOid::try_new("3".repeat(40)).ok()?;

            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            drop(
                crate::provenance::record_worktree_commit_provenance(
                    &state_dir,
                    &mut artifacts,
                    j1,
                    &crate::provenance::WorktreeCommitSpan::started(c1.clone()),
                )
                .ok()?,
            );
            drop(
                crate::provenance::record_worktree_commit_provenance(
                    &state_dir,
                    &mut artifacts,
                    j2,
                    &crate::provenance::WorktreeCommitSpan::completed(c1.clone(), c2),
                )
                .ok()?,
            );
            let missing_digest = crate::provenance::record_worktree_commit_provenance(
                &state_dir,
                &mut artifacts,
                j3,
                &crate::provenance::WorktreeCommitSpan::started(c3),
            )
            .ok()?;
            fs::remove_file(state_dir.join("artifacts").join(missing_digest.as_str())).ok()?;

            let starts = super::super::execution::active_worktree_starts(
                &crate::provenance::DurableProvenanceIndex::load(&state_dir).ok()?,
                &artifacts,
            );
            assert_eq!(starts.len(), 1);
            assert_eq!(starts.get(&j1), Some(&c1));

            fs::write(state_dir.join(crate::provenance::PROVENANCE_LOG_FILE_NAME), b"corrupt\n")
                .ok()?;
            assert!(crate::provenance::DurableProvenanceIndex::load(&state_dir).is_err());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn resume_adds_no_event_if_provenance_log_cannot_be_synced() {
        use std::os::unix::fs::MetadataExt as _;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("provenance-sync").ok()?;
            let plan_path = tmp.write_plan(
                "two.yaml",
                "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
            )?;
            let state_dir = tmp.state_dir("state")?;
            let mut opts = base_options(plan_path);
            opts.state_dir = Some(state_dir.clone());
            opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());
            opts.max_ticks = MaxTicks::const_new::<4>();
            let run = |opts: &RunPlanOptions| {
                let mut runner = FakeProcessRunner::new();
                for _ in 0..2 {
                    runner.push_stdout(
                        r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":["a"]}}"#,
                    );
                }
                let spawner = ThreadedProcessSpawner::new(runner);
                execute_plan_with_spawner(opts, spawner, std::thread::sleep, |_| {})
            };
            assert!(matches!(run(&opts), Err(AppError::TickBudgetExceeded { .. })));

            let dir = Path::new(state_dir.as_str());
            let log = dir.join(crate::provenance::PROVENANCE_LOG_FILE_NAME);
            let append = fs::OpenOptions::new().create(true).append(true).open(&log).ok()?;
            let inode = append.metadata().ok()?.ino();
            let events = fs::read(dir.join("event_log.jsonl")).ok()?;
            let fail_provenance = std::rc::Rc::new(move |file: &fs::File| {
                if file.metadata()?.ino() == inode {
                    return Err(std::io::Error::other("sync failed"));
                }
                file.sync_data()
            });
            opts.resume = ResumeMode::Resume;
            opts.max_ticks = MaxTicks::const_new::<64>();
            let resumed = symbiote_runtime::sync_probe::with_sync(fail_provenance, || run(&opts));
            assert!(matches!(resumed, Err(AppError::Io { operation: "sync provenance log", .. })));
            assert_eq!(fs::read(dir.join("event_log.jsonl")).ok()?, events);
            assert!(run(&opts).is_ok());
            assert!(fs::read(dir.join("event_log.jsonl")).ok()?.len() > events.len());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn resume_truncates_torn_trailing_provenance_line_and_restores_clean_status() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("provenance-torn-resume").ok()?;
            let plan_path = tmp.write_plan(
                "two.yaml",
                "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n  depends_on:\n  - T-A\n",
            )?;
            let state_dir = tmp.state_dir("state")?;
            let mut opts = base_options(plan_path);
            opts.state_dir = Some(state_dir.clone());
            opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());
            opts.max_ticks = MaxTicks::const_new::<4>();
            let run = |opts: &RunPlanOptions| {
                let mut runner = FakeProcessRunner::new();
                for _ in 0..2 {
                    runner.push_stdout(
                        r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":["a"]}}"#,
                    );
                }
                let spawner = ThreadedProcessSpawner::new(runner);
                execute_plan_with_spawner(opts, spawner, std::thread::sleep, |_| {})
            };
            assert!(matches!(run(&opts), Err(AppError::TickBudgetExceeded { .. })));

            let dir = Path::new(state_dir.as_str());
            let prov_path = dir.join(crate::provenance::PROVENANCE_LOG_FILE_NAME);
            fs::write(&prov_path, b"{\"format_version\":1,\"kind\":\"worktree").ok()?;

            let before = crate::status::inspect_session_status(&state_dir).ok()?;
            assert_eq!(
                before.provenance_log_tail_health,
                crate::status::ProvenanceLogTailHealth::TornTrailingLine
            );

            opts.resume = ResumeMode::Resume;
            opts.max_ticks = MaxTicks::const_new::<64>();
            assert!(run(&opts).is_ok());

            let after = crate::status::inspect_session_status(&state_dir).ok()?;
            assert_eq!(
                after.provenance_log_tail_health,
                crate::status::ProvenanceLogTailHealth::Clean
            );
            assert_eq!(fs::read(&prov_path).ok()?, b"");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fresh_and_resume_preflight_propagate_corrupt_event_and_provenance_logs() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("corrupt-event-and-prov").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;

            // 1. Fresh run on a directory with a corrupt event_log.jsonl propagates the store error.
            let bad_fresh_dir = tmp.path.join("bad-fresh");
            fs::create_dir_all(&bad_fresh_dir).ok()?;
            fs::write(bad_fresh_dir.join("event_log.jsonl"), b"not-json\n").ok()?;
            let mut fresh_opts = base_options(plan_path.clone());
            fresh_opts.state_dir = Some(tmp.state_dir("bad-fresh")?);
            assert!(
                execute_plan_with_spawner(
                    &fresh_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    std::thread::sleep,
                    |_| {},
                )
                .is_err()
            );

            // 2. Resumed run with corrupt provenance.jsonl fails closed during read-only preflight.
            let paused_state = tmp.state_dir("paused-corrupt-prov")?;
            let mut first_opts = base_options(plan_path);
            first_opts.state_dir = Some(paused_state.clone());
            first_opts.max_ticks = MaxTicks::const_new::<1>();
            assert!(
                execute_plan_with_spawner(
                    &first_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    std::thread::sleep,
                    |_| {},
                )
                .is_err()
            );
            fs::write(
                Path::new(paused_state.as_str()).join(crate::provenance::PROVENANCE_LOG_FILE_NAME),
                b"corrupt-prov\n",
            )
            .ok()?;
            let mut resume_opts = first_opts;
            resume_opts.resume = ResumeMode::Resume;
            resume_opts.max_ticks = MaxTicks::const_new::<16>();
            assert!(matches!(
                execute_plan_with_spawner(
                    &resume_opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    std::thread::sleep,
                    |_| {},
                ),
                Err(AppError::InvalidConfig { field: "provenance", .. })
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

#[path = "../support/gate_stop.rs"]
pub(super) mod gate_stop;

pub(super) mod streaming_telemetry_and_interrupt {
    use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use core::time::Duration;
    use std::sync::Arc;

    use symbiote_adapter_cli::{
        ProcessError, ProcessOutput, ProcessSpawner, SpawnedProcess, WorkerProgressTelemetry,
    };
    use symbiote_adapter_llm::{CostMicros, TokenCount, TokenUsage};
    use symbiote_kernel::JobId;
    use symbiote_runtime::{
        ClockPort as _, CoordinatorSteeringState, ManualClock, SteeringGuidance,
    };

    use super::*;
    use crate::{
        BudgetStopResumability, WorkerTelemetryEvent,
        execute_plan_with_spawner_clock_and_interrupt, format_interrupted_ndjson,
        format_process_containment_ndjson, format_steering_applied_ndjson,
        format_worker_telemetry_ndjson,
    };

    #[test]
    fn containment_line_says_what_a_cancel_reaches() {
        use symbiote_adapter_cli::ContainmentTier::{FullContainment, ProcessGroupOnly};
        for (tier, name, reach) in [
            (FullContainment, "full_containment", "kills every process"),
            (ProcessGroupOnly, "process_group_only", "can keep running"),
        ] {
            let line = format_process_containment_ndjson(tier);
            let value = serde_json::from_str::<Value>(&line).unwrap_or_default();
            assert_eq!(value["format_version"], json!(1));
            assert_eq!(value["event"], json!("process_containment"));
            assert_eq!(value["containment_tier"], json!(name));
            assert!(
                value["diagnostic"].as_str().is_some_and(|text| text.contains(reach)),
                "{line}"
            );
        }
    }

    struct StreamingTestHandle {
        polls_until_done: usize,
        polls_seen: usize,
        observed_bytes: Arc<AtomicU64>,
        killed: Arc<AtomicBool>,
        stdout: String,
    }

    impl SpawnedProcess for StreamingTestHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            self.polls_seen += 1;
            if self.polls_seen > self.polls_until_done {
                return Ok(Some(ProcessOutput::new(
                    symbiote_adapter_cli::ProcessExit::Exited(
                        symbiote_adapter_cli::ExitCode::SUCCESS,
                    ),
                    self.stdout.clone(),
                    String::new(),
                )));
            }
            if self.polls_seen == 1 {
                self.observed_bytes.store(64, Ordering::Release);
            }
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            self.killed.store(true, Ordering::Release);
            Ok(())
        }

        fn observed_output_bytes(&self) -> u64 {
            self.observed_bytes.load(Ordering::Acquire)
        }
    }

    struct StreamingTestSpawner {
        polls_until_done: usize,
        observed_bytes: Arc<AtomicU64>,
        killed: Arc<AtomicBool>,
        spawns: Arc<AtomicUsize>,
        stdout: String,
    }

    impl ProcessSpawner for StreamingTestSpawner {
        type Handle = StreamingTestHandle;

        fn spawn(
            &mut self,
            _spec: &symbiote_adapter_cli::CommandSpec,
        ) -> Result<Self::Handle, ProcessError> {
            let _ = self.spawns.fetch_add(1, Ordering::AcqRel);
            Ok(StreamingTestHandle {
                polls_until_done: self.polls_until_done,
                polls_seen: 0,
                observed_bytes: Arc::clone(&self.observed_bytes),
                killed: Arc::clone(&self.killed),
                stdout: self.stdout.clone(),
            })
        }
    }

    #[test]
    fn formats_worker_telemetry_steering_and_interrupted_ndjson() {
        let checked = (|| -> Option<()> {
            let progress = WorkerProgressTelemetry {
                job_id: JobId::const_new::<7>(),
                elapsed_ms: 420,
                bytes_observed: 512,
                idle_ms: 20,
            };
            let plain = WorkerTelemetryEvent::from_worker_progress(progress);
            let plain_val: Value =
                serde_json::from_str(&format_worker_telemetry_ndjson(&plain)).ok()?;
            assert_eq!(plain_val["format_version"], json!(1));
            assert_eq!(plain_val["event"], json!("worker_telemetry"));
            assert_eq!(plain_val["job_id"], json!(7));
            assert_eq!(plain_val["elapsed_ms"], json!(420));
            assert_eq!(plain_val["bytes_observed"], json!(512));
            assert!(plain_val["token_usage"].is_null());
            assert!(plain_val["cost_micros"].is_null());

            let usage = TokenUsage::try_new(
                TokenCount::const_new::<1_000>(),
                TokenCount::const_new::<200>(),
                TokenCount::const_new::<300>(),
                TokenCount::const_new::<50>(),
            )
            .ok()?;
            let accounted =
                plain.with_accounting(Some(usage), Some(CostMicros::const_new::<950>()));
            let accounted_val: Value =
                serde_json::from_str(&format_worker_telemetry_ndjson(&accounted)).ok()?;
            assert_eq!(accounted_val["token_usage"]["input_tokens"], json!(1_000));
            assert_eq!(accounted_val["token_usage"]["cached_input_tokens"], json!(200));
            assert_eq!(accounted_val["token_usage"]["output_tokens"], json!(300));
            assert_eq!(accounted_val["token_usage"]["reasoning_tokens"], json!(50));
            assert_eq!(accounted_val["token_usage"]["total_tokens"], json!(1_300));
            assert_eq!(accounted_val["cost_micros"], json!(950));

            let guidance =
                SteeringGuidance::try_new("focus on failing unit tests".to_owned()).ok()?;
            let steering_val: Value = serde_json::from_str(&format_steering_applied_ndjson(
                CoordinatorSteeringState::Paused,
                1,
                Some(&guidance),
            ))
            .ok()?;
            assert_eq!(steering_val["format_version"], json!(1));
            assert_eq!(steering_val["event"], json!("steering_applied"));
            assert_eq!(steering_val["steering_state"], json!("paused"));
            assert_eq!(steering_val["pending_guidance_count"], json!(1));
            assert_eq!(steering_val["guidance"], json!("focus on failing unit tests"));

            let interrupted_val: Value = serde_json::from_str(&format_interrupted_ndjson(
                &crate::InterruptResumability::Clean(BudgetStopResumability::Resumable),
                &[JobId::const_new::<2>(), JobId::const_new::<5>()],
            ))
            .ok()?;
            assert_eq!(interrupted_val["format_version"], json!(1));
            assert_eq!(interrupted_val["event"], json!("interrupted"));
            assert_eq!(interrupted_val["resumability"], json!("resumable"));
            assert_eq!(interrupted_val["cancelled_job_ids"], json!([2, 5]));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn streams_active_and_completed_telemetry_and_drains_interrupts_cleanly() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("telemetry-and-interrupt").ok()?;
            let plan_path = tmp.write_plan(
                "plan.yaml",
                "tasks:\n  - id: T-1\n    title: Streaming task\n    status: pending\n",
            )?;

            // 1. Streaming active + completed worker_telemetry NDJSON with advancing ManualClock.
            let mut opts = base_options(plan_path.clone());
            opts.liveness_timeout_secs =
                Some(symbiote_adapter_cli::LivenessTimeoutSecs::const_new::<30>());
            opts.build_cache = symbiote_adapter_cli::SharedBuildCacheMode::Sccache;
            let clock = Arc::new(ManualClock::new());
            let sleep_clock = Arc::clone(&clock);
            let observed_bytes = Arc::new(AtomicU64::new(0));
            let killed = Arc::new(AtomicBool::new(false));
            let spawns = Arc::new(AtomicUsize::new(0));
            let interrupt = AtomicBool::new(false);
            let mut lines = Vec::new();
            let output = execute_plan_with_spawner_clock_and_interrupt(
                &opts,
                StreamingTestSpawner {
                    polls_until_done: 2,
                    observed_bytes: Arc::clone(&observed_bytes),
                    killed: Arc::clone(&killed),
                    spawns: Arc::clone(&spawns),
                    stdout: agy_ok("streamed"),
                },
                Arc::clone(&clock),
                &interrupt,
                |_| {
                    let _ = sleep_clock.advance_millis(100);
                },
                |line| lines.push(line.to_owned()),
            )
            .ok()?;
            assert!(matches!(output, PlanExecutionOutput::Executed(_)));
            let telemetry_events: Vec<Value> = lines
                .iter()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|val| val["event"] == json!("worker_telemetry"))
                .collect();
            assert!(telemetry_events.len() >= 2);
            assert!(telemetry_events.iter().any(|val| val["bytes_observed"] == json!(64)));
            assert!(
                telemetry_events.iter().any(|val| val["elapsed_ms"].as_u64().unwrap_or(0) >= 100)
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn cooperative_interrupt_drains_transient_and_durable_sessions_cleanly() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("interrupt-drain").ok()?;
            let plan_path = tmp.write_plan(
                "plan.yaml",
                "tasks:\n  - id: T-1\n    title: Streaming task\n    status: pending\n",
            )?;
            let opts = base_options(plan_path);

            // A transient interrupt stops the worker without changing admission steering.
            let transient_killed = Arc::new(AtomicBool::new(false));
            let transient_interrupt = Arc::new(AtomicBool::new(false));
            let trigger_flag = Arc::clone(&transient_interrupt);
            let mut transient_lines = Vec::new();
            let transient_err = execute_plan_with_spawner_clock_and_interrupt(
                &opts,
                StreamingTestSpawner {
                    polls_until_done: 100,
                    observed_bytes: Arc::new(AtomicU64::new(0)),
                    killed: Arc::clone(&transient_killed),
                    spawns: Arc::new(AtomicUsize::new(0)),
                    stdout: agy_ok("never"),
                },
                Arc::new(ManualClock::new()),
                &transient_interrupt,
                |_| {
                    trigger_flag.store(true, Ordering::Release);
                },
                |line| transient_lines.push(line.to_owned()),
            );
            assert_eq!(
                transient_err,
                Err(AppError::Interrupted {
                    resumability: crate::InterruptResumability::Clean(
                        BudgetStopResumability::Transient
                    )
                })
            );
            assert!(transient_killed.load(Ordering::Acquire));
            assert!(transient_lines.iter().any(|l| l.contains("\"event\":\"steering_applied\"")));
            assert!(transient_lines.iter().any(|l| l.contains("\"steering_state\":\"running\"")));
            assert!(transient_lines.iter().any(|l| l.contains("\"event\":\"interrupted\"")));

            // A durable interrupt returns Resumable without requesting cancellation.
            let mut durable_opts = opts;
            durable_opts.state_dir = Some(tmp.state_dir("durable-interrupt")?);
            let durable_killed = Arc::new(AtomicBool::new(false));
            let durable_interrupt = Arc::new(AtomicBool::new(false));
            let durable_trigger = Arc::clone(&durable_interrupt);
            let durable_err = execute_plan_with_spawner_clock_and_interrupt(
                &durable_opts,
                StreamingTestSpawner {
                    polls_until_done: 100,
                    observed_bytes: Arc::new(AtomicU64::new(0)),
                    killed: Arc::clone(&durable_killed),
                    spawns: Arc::new(AtomicUsize::new(0)),
                    stdout: agy_ok("never"),
                },
                Arc::new(ManualClock::new()),
                &durable_interrupt,
                |_| {
                    durable_trigger.store(true, Ordering::Release);
                },
                |_| {},
            );
            assert_eq!(
                durable_err,
                Err(AppError::Interrupted {
                    resumability: crate::InterruptResumability::Clean(
                        BudgetStopResumability::Resumable
                    )
                })
            );
            assert!(durable_killed.load(Ordering::Acquire));
            let log = symbiote_runtime::FileEventLogStore::load_snapshot_readonly(
                durable_opts.state_dir.as_ref()?.as_str(),
            )
            .ok()?;
            assert!(
                log.accepted.iter().any(|event| matches!(
                    event.payload(),
                    symbiote_kernel::Fact::JobInDoubt { .. }
                ))
            );
            assert!(!log.accepted.iter().any(|event| matches!(
                event.payload(),
                symbiote_kernel::Fact::CancelRequested { .. }
            )));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone, Copy)]
    pub(crate) enum StopAfter {
        Attempt(usize, CliExecutionMode),
        Output,
        Evidence(u64),
        Prerequisite,
        Never,
        Oversleep,
    }

    #[derive(Clone)]
    struct LateStop<'a> {
        attempts: &'a AtomicUsize,
        stop: StopAfter,
        clock: &'a ManualClock,
    }

    impl ProcessSpawner for LateStop<'_> {
        type Handle = Self;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self, ProcessError> {
            let mut handle = self.clone();
            if spec.args.as_slice().join(" ").contains("T-FAST") {
                handle.stop = StopAfter::Prerequisite;
            }
            Ok(handle)
        }
    }

    impl SpawnedProcess for LateStop<'_> {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            if matches!(self.stop, StopAfter::Prerequisite) && self.clock.now().as_millis() > 0 {
                return Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, agy_ok("ready"), "")));
            }
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            let count = self.attempts.fetch_add(1, Ordering::Relaxed) + 1;
            if let StopAfter::Attempt(n, _) = self.stop {
                let _ = self.clock.advance_millis(230);
                if n == count {
                    return Ok(());
                }
            }
            Err(ProcessError::NoScriptedResponse)
        }

        fn poll_stop_status(&mut self) -> symbiote_adapter_cli::ProcessStopStatus {
            use symbiote_adapter_cli::ProcessStopStatus;
            if matches!(self.stop, StopAfter::Attempt(n, _) if n == self.attempts.load(Ordering::Relaxed))
                && let ProcessStopStatus::ConfirmedWithOutput { termination, .. } =
                    gate_stop::confirmed()
            {
                return ProcessStopStatus::ConfirmedStopped(termination);
            }
            ProcessStopStatus::StillRunning
        }

        fn poll_stop_status_after_kill_exhaustion(
            &mut self,
        ) -> symbiote_adapter_cli::ProcessStopStatus {
            use symbiote_adapter_cli::ProcessStopStatus;
            let elapsed = self.clock.now().as_millis();
            if matches!(self.stop, StopAfter::Evidence(at) if elapsed >= at)
                && let ProcessStopStatus::ConfirmedWithOutput { termination, .. } =
                    gate_stop::confirmed()
            {
                return ProcessStopStatus::ConfirmedStopped(termination);
            }
            if matches!(self.stop, StopAfter::Output) && elapsed >= 1_550 {
                let mut status = gate_stop::confirmed();
                if let ProcessStopStatus::ConfirmedWithOutput { output, .. } = &mut status {
                    *output = ProcessOutput::new(ProcessExit::SUCCESS, agy_ok("late"), "");
                }
                return status;
            }
            ProcessStopStatus::StillRunning
        }

        fn adopt_orphan_on_drop(&self) -> bool {
            false
        }
    }

    pub(crate) fn check_signal_drain(stop: StopAfter, poll: u16) {
        let tmp = TempPlanDir::new("late-stop").expect("directory");
        let git = tmp.path.join("repo/.git");
        fs::create_dir_all(&git).expect("repo");
        let oid = "a".repeat(40);
        fs::write(git.join("HEAD"), &oid).expect("HEAD");
        let path = tmp
            .write_plan(
                "plan.yaml",
                "tasks:\n- id: T-1\n  title: Stop\n  status: pending\n  git_worktree_path: repo\n",
            )
            .expect("plan");
        let mut opts = base_options(path);
        opts.poll_ms = poll.to_string().parse().expect("interval");
        if let StopAfter::Attempt(_, mode) = stop {
            opts.worker_mode = mode;
        }
        let flag = AtomicBool::new(false);
        let state = tmp.state_dir("session").expect("state");
        opts.state_dir = Some(state.clone());
        let attempts = AtomicUsize::new(0);
        let clock = ManualClock::new();
        let mut waits = 0;
        let mut lines = Vec::new();

        let result = execute_plan_with_spawner_clock_and_interrupt(
            &opts,
            LateStop { attempts: &attempts, stop, clock: &clock },
            &clock,
            &flag,
            |delay| {
                assert_eq!(delay, Duration::from_millis(50));
                let _ = clock.advance(delay);
                if matches!(stop, StopAfter::Oversleep) {
                    let _ = clock.advance_millis(2_000);
                }
                waits += 1;
                assert!(waits <= 31);
            },
            |line| {
                let value: Value = serde_json::from_str(line).expect("progress");
                if value["event"] == "job_running" {
                    flag.store(true, Ordering::Release);
                }
                lines.push(value);
            },
        );

        let error = result.expect_err("interruption");
        assert_eq!(error.cli_exit_code(), crate::CliExitCode::Interrupted);
        let last = lines.last().expect("interrupted line");
        assert_eq!(last["event"], "interrupted");
        assert_eq!(last["cancelled_job_ids"], json!([1]));
        let status = crate::inspect_session_status(&state).expect("status");
        if let StopAfter::Attempt(confirm_at, _) = stop {
            assert_eq!(attempts.load(Ordering::Relaxed), confirm_at);
            assert_eq!(waits, confirm_at - 2);
        } else {
            assert_eq!(attempts.load(Ordering::Relaxed), 17);
            assert_eq!(waits, 31);
        }
        if matches!(stop, StopAfter::Attempt(..) | StopAfter::Evidence(_)) {
            if opts.worker_mode == CliExecutionMode::WorkspaceWrite {
                assert_eq!(last["resumability"], "reconcile_required");
                assert_eq!(status.disposition, crate::StatusDisposition::InDoubt);
                let message = error.to_string();
                assert!(message.contains("sym reconcile before --resume"), "{message}");
                assert!(!message.contains("cleanly"));
                assert!(!message.contains("still be running"));
                return;
            }
            assert_eq!(last["resumability"], "resumable");
            assert_eq!(
                error.to_string(),
                "session interrupted cleanly; pass --resume with --state-dir to continue"
            );
            assert_eq!(status.disposition, crate::StatusDisposition::Active);
            assert!(lines.iter().any(|line| line["event"] == "retry_evidence_recorded"));
            assert!(matches!(&status.jobs[0].worktree_commits,
                crate::provenance::WorktreeCommitProvenance::Resolved { span, .. }
                if span.end_commit.as_ref().map(crate::provenance::GitCommitOid::as_str) == Some(oid.as_str())
            ));
        } else if matches!(stop, StopAfter::Output) {
            assert_eq!(last["resumability"], "resumable");
            assert_eq!(status.disposition, crate::StatusDisposition::Completed);
            assert!(lines.iter().any(|line| line["event"] == "job_succeeded"));
        } else {
            assert_eq!(last["resumability"], "reconcile_required");
            let message = error.to_string();
            assert!(message.contains("may still be running"), "{message}");
            assert!(message.contains("job=1 (T-1)"), "{message}");
            assert!(message.contains("before sym reconcile"), "{message}");
            assert!(!message.contains("cleanly"));
            assert_eq!(status.disposition, crate::StatusDisposition::InDoubt);
        }
    }

    /// Bound to `spec/features/app.feature` (`@APP-57`, `@APP-58`).
    #[test]
    fn waits_for_a_late_stop_and_warns_when_confirmation_never_arrives() {
        check_signal_drain(StopAfter::Attempt(17, CliExecutionMode::ReadOnly), 50);
        check_signal_drain(StopAfter::Attempt(4, CliExecutionMode::WorkspaceWrite), 10);
        check_signal_drain(StopAfter::Oversleep, 50);
        check_signal_drain(StopAfter::Output, 50);
        check_signal_drain(StopAfter::Evidence(1_550), 1);
        check_signal_drain(StopAfter::Never, 60_000);
    }

    pub(crate) fn check_ready_jobs(tasks: usize) {
        use core::fmt::Write as _;

        let tmp = TempPlanDir::new("interrupt-progress").expect("directory");
        let mut yaml = String::from(
            "tasks:\n- id: T-FAST\n  title: First\n  status: pending\n- id: T-SLOW\n  title: Second\n  status: pending\n",
        );
        for index in 0..tasks {
            writeln!(
                yaml,
                "- id: T-{index}\n  title: Fix\n  status: pending\n  depends_on: [T-FAST]"
            )
            .expect("task");
        }
        let mut opts = base_options(tmp.write_plan("plan.yaml", &yaml).expect("plan"));
        opts.state_dir = Some(tmp.state_dir("session").expect("state"));
        opts.poll_ms = PollIntervalMs::const_new::<50>();
        let flag = AtomicBool::new(false);
        let attempts = AtomicUsize::new(0);
        let clock = ManualClock::new();
        let mut waits = 0;
        let mut created = 0;
        let mut evidence = None;

        // The fast worker finishes after the first 50 ms poll. Its sibling
        // needs another 749 ms after the stop retries.
        let result = execute_plan_with_spawner_clock_and_interrupt(
            &opts,
            LateStop { attempts: &attempts, stop: StopAfter::Evidence(799), clock: &clock },
            &clock,
            &flag,
            |delay| {
                if flag.load(Ordering::Acquire) {
                    assert_eq!(delay, Duration::from_millis(50));
                    waits += 1;
                    assert!(waits <= 31);
                }
                let _ = clock.advance(delay);
            },
            |line| {
                let value: Value = serde_json::from_str(line).expect("progress");
                if value["event"] == "job_succeeded" && value["job_id"] == 2 {
                    flag.store(true, Ordering::Release);
                } else if flag.load(Ordering::Acquire) && value["event"] == "job_created" {
                    created += 1;
                } else if value["event"] == "retry_evidence_recorded" {
                    evidence = value["job_id"].as_u64();
                }
            },
        );

        assert_eq!(
            result,
            Err(AppError::Interrupted {
                resumability: crate::InterruptResumability::Clean(
                    BudgetStopResumability::Resumable
                ),
            })
        );
        assert_eq!(created, tasks);
        assert_eq!(attempts.load(Ordering::Relaxed), 17);
        assert_eq!(waits, 15);
        assert_eq!(evidence, Some(3));
    }

    #[test]
    fn saves_late_evidence_when_many_jobs_become_ready_at_the_signal() {
        check_ready_jobs(50);
    }

    pub(crate) fn check_advancing_limit(initial_waits: usize) {
        use super::super::execution::{InterruptPoll, drain_interrupt};

        // One tick short of the guard, blocking again must use exactly
        // the remaining waits and one final poll. At the guard it must stop.
        for (advances, expected_waits, expected_polls) in
            [(9_999, 31, 9_999 + 32), (10_000, initial_waits, 10_000 + initial_waits)]
        {
            let advancing = initial_waits..initial_waits + advances;
            let mut polls = 0;
            let mut waits = 0;

            let result = drain_interrupt(
                || {
                    let advanced = advancing.contains(&polls);
                    polls += 1;
                    assert!(polls <= expected_polls);
                    Ok(if advanced { InterruptPoll::Advanced } else { InterruptPoll::Blocked })
                },
                &mut |kind, delay| {
                    assert_eq!(kind, symbiote_runtime::DrainWaitKind::WorkerDrain);
                    assert_eq!(delay, Duration::from_millis(50));
                    waits += 1;
                },
            );

            assert_eq!(result, Ok(()));
            assert_eq!(polls, expected_polls);
            assert_eq!(waits, expected_waits);
        }
    }

    #[test]
    fn limits_advancing_ticks_independently_of_waits() {
        check_advancing_limit(0);
        check_advancing_limit(31);
    }

    pub(crate) fn check_transient_interrupt(stop: StopAfter, poll: u16, message: &str) {
        let tmp = TempPlanDir::new("interrupt-transient").expect("directory");
        let plan = "tasks:\n- id: T-1\n  title: Stop\n  status: pending\n";
        let mut opts = base_options(tmp.write_plan("plan.yaml", plan).expect("plan"));
        opts.worker_mode = CliExecutionMode::WorkspaceWrite;
        opts.poll_ms = poll.to_string().parse().expect("interval");
        let flag = AtomicBool::new(false);
        let attempts = AtomicUsize::new(0);
        let clock = ManualClock::new();
        let mut last = Value::Null;
        let mut waits = 0;

        let result = execute_plan_with_spawner_clock_and_interrupt(
            &opts,
            LateStop { attempts: &attempts, stop, clock: &clock },
            &clock,
            &flag,
            |delay| {
                assert_eq!(delay, Duration::from_millis(50));
                waits += 1;
                assert!(waits <= 31);
                let _ = clock.advance(delay);
            },
            |line| {
                last = serde_json::from_str(line).expect("progress");
                if last["event"] == "job_running" {
                    flag.store(true, Ordering::Release);
                }
            },
        );

        let error = result.expect_err("interruption");
        assert_eq!(error.cli_exit_code(), crate::CliExitCode::Interrupted);
        assert_eq!(error.to_string(), message);
        assert_eq!(
            last,
            json!({
                "format_version": 1, "event": "interrupted",
                "resumability": "transient", "cancelled_job_ids": [1],
            })
        );
        assert_eq!(waits, if matches!(stop, StopAfter::Never) { 31 } else { 0 });
    }

    #[test]
    fn reports_transient_doubt_and_warns_only_for_unconfirmed_stops() {
        check_transient_interrupt(
            StopAfter::Attempt(2, CliExecutionMode::WorkspaceWrite),
            50,
            "session interrupted with jobs in doubt",
        );
        check_transient_interrupt(
            StopAfter::Never,
            1,
            "session interrupted. A program may still be running for job=1 (T-1). Check that each program has stopped",
        );
    }

    #[test]
    fn handle_interrupt_cancels_already_cancel_requested_in_flight_job_cleanly() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("interrupt-pre-cancel").ok()?;
            let plan_path = tmp.write_plan(
                "plan.yaml",
                "tasks:\n  - id: T-1\n    title: Already cancelling task\n    status: pending\n",
            )?;
            let opts = base_options(plan_path.clone());
            let compiled = load_and_compile_plan(&plan_path, opts.filter).ok()?;
            let killed = Arc::new(AtomicBool::new(false));
            let spawner = StreamingTestSpawner {
                polls_until_done: 100,
                observed_bytes: Arc::new(AtomicU64::new(0)),
                killed: Arc::clone(&killed),
                spawns: Arc::new(AtomicUsize::new(0)),
                stdout: agy_ok("never"),
            };
            let provider_cfg = crate::session::build_cli_provider_config(
                opts.provider.to_cli_provider_kind(),
                None,
                opts.worker_mode,
                &opts.env_passthrough,
            );
            let shared = super::super::gate_worker::SharedSpawner::new(spawner);
            let clock = Arc::new(ManualClock::new());
            let cli_worker = symbiote_adapter_cli::ConcurrentCliWorkerPort::with_clock(
                provider_cfg,
                super::super::PinnedWorktreeSpawner::new(shared.clone(), Arc::clone(&clock)),
                Arc::clone(&clock),
                Vec::new(),
            )
            .into_ordered();
            let worker = super::super::gate_worker::PlanGateWorkerPort::new(
                cli_worker,
                super::super::PinnedWorktreeSpawner::new(shared, Arc::clone(&clock)),
                clock,
                super::super::gate_worker::GateRouteTable::new(),
            );
            let mut coord = symbiote_runtime::Coordinator::with_context_sink(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                worker,
                symbiote_runtime::DeterministicEnv::new(),
                symbiote_scheduler::SchedulerPolicy::new(
                    symbiote_scheduler::Capacity::const_new::<1>(),
                    symbiote_scheduler::CausalFifoRanker,
                ),
                symbiote_context::ContextStore::new(),
                symbiote_runtime::NoopContextSink,
            );
            let session_id = symbiote_kernel::SessionId::const_new::<1>();
            coord
                .start_session(
                    session_id,
                    compiled.workflow().clone(),
                    symbiote_context::Context::empty(),
                    symbiote_petri::GuardTag::const_new::<1>(),
                )
                .ok()?;
            // Step until the job is Submitted (tick 1: Create, tick 2: Submit).
            for _ in 0..3 {
                drop(coord.tick().ok()?);
            }
            // Mark cancel_requested and pause admissions before triggering interrupt while job is still in flight.
            let job_id = JobId::const_new::<1>();
            drop(coord.request_cancel(job_id).ok()?);
            drop(coord.pause_admissions().ok()?);
            let params = super::super::execution::PlanLoopParams {
                options: &opts,
                compiled: &compiled,
                steps: &[],
                effective_capacity: symbiote_scheduler::Capacity::const_new::<1>(),
                max_ticks: opts.max_ticks,
                poll_ms: opts.poll_ms,
                max_blocked_polls: opts.max_blocked_polls,
            };
            let mut events = Vec::new();
            let err = super::super::execution::drive_plan_coordinator(
                &mut coord,
                session_id,
                &params,
                None,
                &AtomicBool::new(true),
                &mut |_, _| {},
                &mut |line| events.push(line.to_owned()),
                &mut io::sink(),
            );
            assert_eq!(
                err,
                Err(AppError::Interrupted {
                    resumability: crate::InterruptResumability::Clean(
                        BudgetStopResumability::Transient
                    )
                })
            );
            assert!(killed.load(Ordering::Acquire));
            assert_eq!(coord.steering_state(), CoordinatorSteeringState::Paused);
            assert!(events.iter().any(|l| l.contains("\"steering_state\":\"paused\"")));
            assert!(events.iter().any(|l| l.contains("\"event\":\"interrupted\"")));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn telemetry_emission_tracker_deduplicates_active_and_completed_snapshots() {
        let mut tracker = super::super::execution::TelemetryEmissionTracker::default();
        let mut lines = Vec::new();
        let job_id = JobId::const_new::<1>();

        let zero = symbiote_adapter_cli::WorkerProgressTelemetry {
            job_id,
            elapsed_ms: 0,
            bytes_observed: 0,
            idle_ms: 0,
        };
        let bytes_only =
            symbiote_adapter_cli::WorkerProgressTelemetry { bytes_observed: 12, ..zero };
        let elapsed_only = symbiote_adapter_cli::WorkerProgressTelemetry {
            elapsed_ms: 50,
            bytes_observed: 0,
            ..zero
        };

        // Zero elapsed and zero bytes is suppressed; bytes-only emits once; duplicate is suppressed.
        tracker.emit_active(&[zero, bytes_only, bytes_only], &mut |l| lines.push(l.to_owned()));
        assert_eq!(lines.len(), 1);

        // Completed with identical (elapsed_ms, bytes_observed) as prior is suppressed.
        tracker.emit_completed(job_id, Some(bytes_only), &mut |l| lines.push(l.to_owned()));
        assert_eq!(lines.len(), 1);

        // Active with prior followed by zero completed snapshot still emits because prior was present.
        tracker.emit_active(&[bytes_only], &mut |l| lines.push(l.to_owned()));
        assert_eq!(lines.len(), 2);
        tracker.emit_completed(job_id, Some(zero), &mut |l| lines.push(l.to_owned()));
        assert_eq!(lines.len(), 3);

        // Completed with no prior and zero elapsed is suppressed; elapsed > 0 emits; None is no-op.
        tracker.emit_completed(job_id, Some(zero), &mut |l| lines.push(l.to_owned()));
        assert_eq!(lines.len(), 3);
        tracker.emit_completed(job_id, Some(elapsed_only), &mut |l| lines.push(l.to_owned()));
        assert_eq!(lines.len(), 4);
        tracker.emit_completed(job_id, None, &mut |l| lines.push(l.to_owned()));
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn validate_concurrent_write_workdirs_handles_external_deps_and_reverse_step_order() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("workdir-reverse-order").ok()?;
            let plan_path = tmp.write_plan(
                "plan.yaml",
                concat!(
                    "tasks:\n",
                    "  - id: T-DONE\n",
                    "    title: Completed prereq\n",
                    "    status: completed\n",
                    "  - id: T-FIRST\n",
                    "    title: First runnable task\n",
                    "    status: pending\n",
                    "    depends_on:\n",
                    "      - T-DONE\n",
                    "  - id: T-SECOND\n",
                    "    title: Dependent runnable task\n",
                    "    status: pending\n",
                    "    depends_on:\n",
                    "      - T-FIRST\n",
                ),
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let workdir =
                symbiote_adapter_cli::WorkingDir::try_new(tmp.path.to_string_lossy().into_owned())
                    .ok()?;
            let mut steps: Vec<super::super::CompiledStepSummary> = compiled
                .bindings()
                .values()
                .filter_map(|binding| {
                    binding.task().map(|task| super::super::CompiledStepSummary::Task {
                        transition_id: binding.transition_id(),
                        task: task.clone(),
                        working_dir: workdir.clone(),
                    })
                })
                .collect();
            steps.reverse();
            assert_eq!(
                validate_concurrent_write_workdirs(
                    &steps,
                    CliExecutionMode::WorkspaceWrite,
                    Capacity::const_new::<2>(),
                ),
                Ok(())
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn classify_terminal_view_and_plan_serde_cover_composite_and_plan_domain_types() {
        use symbiote_kernel::CapabilityId;
        use symbiote_petri::{
            GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionBody, TransitionId,
            WorkflowNet,
        };

        let checked = (|| -> Option<()> {
            let p_in = PlaceId::const_new::<1>();
            let p_out = PlaceId::const_new::<2>();
            let t_comp = TransitionId::const_new::<1>();
            let child_wf =
                symbiote_atlas::sequence(vec![CapabilityId::const_new::<1001>()]).ok()?;
            let comp_net = PetriNet::try_new(
                vec![p_in, p_out],
                vec![
                    Transition::try_new(
                        t_comp,
                        vec![InputPort::dependency(p_in, None)],
                        vec![p_out],
                        TransitionBody::Composite(Box::new(child_wf)),
                    )
                    .ok()?,
                ],
            )
            .ok()?;
            let comp_wf = WorkflowNet::try_new(comp_net, p_in, p_out, Vec::new()).ok()?;

            let mut fake_runner = FakeProcessRunner::new();
            fake_runner.push_stdout(agy_ok("child-ok"));
            let worker = symbiote_adapter_cli::CliWorkerPort::with_clock(
                symbiote_adapter_cli::CliProviderConfig::agy(),
                fake_runner,
                ManualClock::new(),
                Vec::new(),
            );
            let mut coord = symbiote_runtime::Coordinator::with_context_sink(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                worker,
                symbiote_runtime::DeterministicEnv::new(),
                symbiote_scheduler::SchedulerPolicy::new(
                    Capacity::const_new::<1>(),
                    symbiote_scheduler::CausalFifoRanker,
                ),
                symbiote_context::ContextStore::new(),
                symbiote_runtime::NoopContextSink,
            );
            drop(
                coord
                    .start_session(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        comp_wf,
                        symbiote_context::Context::try_new(vec!["comp".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            assert!(super::super::execution::classify_terminal_view(coord.view()).is_none());

            let mut saw_ready_exit = false;
            for _ in 0..8 {
                drop(coord.tick().ok()?);
                if !coord.view().ready_composite_exits().is_empty() {
                    assert!(
                        super::super::execution::classify_terminal_view(coord.view()).is_none()
                    );
                    saw_ready_exit = true;
                    break;
                }
            }
            assert!(saw_ready_exit);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn unrecoverable_in_doubt_at_budget_returns_none_for_synthetic_in_doubt() {
        use symbiote_petri::GuardTag;
        use symbiote_runtime::EventLogStore as _;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("synth-in-doubt-budget").ok()?;
            let plan_path = tmp.write_plan(
                "plan.yaml",
                concat!(
                    "tasks:\n",
                    "  - id: T-A\n",
                    "    title: Root A\n",
                    "    status: pending\n",
                    "  - id: T-B\n",
                    "    title: Root B\n",
                    "    status: pending\n",
                ),
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::All).ok()?;
            let mut synth_coord = symbiote_runtime::Coordinator::with_context_sink(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                symbiote_adapter_cli::ConcurrentCliWorkerPort::with_clock(
                    symbiote_adapter_cli::CliProviderConfig::agy(),
                    StreamingTestSpawner {
                        polls_until_done: 100,
                        observed_bytes: Arc::new(AtomicU64::new(0)),
                        killed: Arc::new(AtomicBool::new(false)),
                        spawns: Arc::new(AtomicUsize::new(0)),
                        stdout: agy_ok("never"),
                    },
                    Arc::new(ManualClock::new()),
                    Vec::new(),
                ),
                symbiote_runtime::DeterministicEnv::new(),
                symbiote_scheduler::SchedulerPolicy::new(
                    Capacity::const_new::<1>(),
                    symbiote_scheduler::CausalFifoRanker,
                ),
                symbiote_context::ContextStore::new(),
                symbiote_runtime::NoopContextSink,
            );
            drop(
                synth_coord
                    .start_session(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        compiled.workflow().clone(),
                        symbiote_context::Context::try_new(vec!["synth".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            drop(synth_coord.tick().ok()?);
            drop(synth_coord.tick().ok()?);
            // Recover with an unowned worker so mark_in_doubt accepts the in-flight synthetic job.
            let snap = synth_coord.store().load_snapshot().ok()?;
            let mut rec_store = symbiote_runtime::InMemoryEventLogStore::new();
            for acc in snap.accepted {
                let _ = rec_store.persist_accepted(&acc);
            }
            let mut recovered = symbiote_runtime::Coordinator::recover_with_context_sink(
                rec_store,
                symbiote_atlas::InMemoryPatternCatalog::new(),
                symbiote_adapter_cli::ConcurrentCliWorkerPort::with_clock(
                    symbiote_adapter_cli::CliProviderConfig::agy(),
                    StreamingTestSpawner {
                        polls_until_done: 100,
                        observed_bytes: Arc::new(AtomicU64::new(0)),
                        killed: Arc::new(AtomicBool::new(false)),
                        spawns: Arc::new(AtomicUsize::new(0)),
                        stdout: agy_ok("never"),
                    },
                    Arc::new(ManualClock::new()),
                    Vec::new(),
                ),
                symbiote_runtime::DeterministicEnv::new(),
                *synth_coord.policy(),
                synth_coord.contexts().clone(),
                symbiote_runtime::NoopContextSink,
            )
            .ok()?;
            drop(recovered.mark_in_doubt(JobId::const_new::<1>()).ok()?);
            assert_eq!(
                super::super::execution::unrecoverable_in_doubt_at_budget(
                    recovered.view(),
                    &compiled,
                    *recovered.policy(),
                ),
                None
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn plan_domain_types_round_trip_serde_json_and_reject_invalid_values() {
        fn check_serde<T>(val: T, bad: &str) -> Option<()>
        where
            T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + core::fmt::Debug,
        {
            let encoded = serde_json::to_string(&val).ok()?;
            assert_eq!(serde_json::from_str::<T>(&encoded).ok(), Some(val));
            assert!(serde_json::from_str::<T>(bad).is_err());
            Some(())
        }

        let checked = (|| -> Option<()> {
            check_serde(symbiote_plan::PlanYaml::try_new("tasks: []".to_owned()).ok()?, "\"\"")?;
            check_serde(symbiote_plan::TaskId::try_new("T-1".to_owned()).ok()?, "\"\"")?;
            check_serde(symbiote_plan::TaskTitle::try_new("Title".to_owned()).ok()?, "\"\"")?;
            check_serde(symbiote_plan::TaskDescription::try_new("Desc".to_owned()).ok()?, "\"\"")?;
            check_serde(
                symbiote_plan::TaskBranch::try_new("dkubb/add/x".to_owned()).ok()?,
                "\"\"",
            )?;
            check_serde(
                symbiote_plan::TaskWorktreePath::try_new("/tmp/wt".to_owned()).ok()?,
                "\"\"",
            )?;
            check_serde(symbiote_plan::TaskAssignee::try_new("alice".to_owned()).ok()?, "\"\"")?;
            for status in [
                symbiote_plan::TaskStatus::Pending,
                symbiote_plan::TaskStatus::Active,
                symbiote_plan::TaskStatus::Completed,
                symbiote_plan::TaskStatus::Error,
            ] {
                check_serde(status, "\"invalid\"")?;
            }
            for filter in [
                symbiote_plan::PlanFilter::All,
                symbiote_plan::PlanFilter::Runnable,
                symbiote_plan::PlanFilter::PendingOnly,
            ] {
                check_serde(filter, "\"invalid\"")?;
            }
            for kind in [PlanStepKind::PlanFork, PlanStepKind::Task, PlanStepKind::PlanJoin] {
                check_serde(kind, "\"invalid\"")?;
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn validate_resume_state_readonly_rejects_missing_or_empty_event_log() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-empty-state").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );

            // Empty directory (no event_log.jsonl) fails with empty_resume_state_error.
            let empty_dir = tmp.path.join("empty-state");
            fs::create_dir(&empty_dir).ok()?;
            let empty_state_dir = tmp.state_dir("empty-state")?;
            let missing_log = super::super::validate_resume_state_readonly(
                &empty_state_dir,
                &compiled,
                &steps,
                &bindings,
                opts.capacity,
                None,
            );
            assert!(matches!(
                missing_log,
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("cannot resume empty state directory")
                        && detail.contains("zero persisted events")
            ));

            // Directory with only empty contexts.jsonl also reports zero persisted events.
            fs::write(empty_dir.join("contexts.jsonl"), b"").ok()?;
            let empty_ctx_log = super::super::validate_resume_state_readonly(
                &empty_state_dir,
                &compiled,
                &steps,
                &bindings,
                opts.capacity,
                None,
            );
            assert!(matches!(
                empty_ctx_log,
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("cannot resume empty state directory")
                        && detail.contains("zero persisted events")
            ));

            // Directory with zero-byte event_log.jsonl also hits empty_resume_state_error.
            fs::write(empty_dir.join("event_log.jsonl"), b"").ok()?;
            let zero_log = super::super::validate_resume_state_readonly(
                &empty_state_dir,
                &compiled,
                &steps,
                &bindings,
                opts.capacity,
                None,
            );
            assert!(matches!(
                zero_log,
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("cannot resume empty state directory")
                        && detail.contains("zero persisted events")
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn validate_resume_state_readonly_rejects_missing_event_log_beside_state_as_damage() {
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("resume-missing-log-damage").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let opts = base_options(plan_path.clone());
            let (_, steps, base_dir) = super::super::build_plan_router_with_base(
                &plan_path,
                &compiled,
                ExecutionMode::Execute,
            )
            .ok()?;
            let bindings = super::super::build_persisted_plan_bindings(
                &compiled,
                &steps,
                &opts,
                opts.capacity.resolve_fresh(),
                &base_dir,
            );
            let dir = tmp.path.join("damaged-state");
            fs::create_dir(&dir).ok()?;
            let state_dir = tmp.state_dir("damaged-state")?;
            let check = || {
                super::super::validate_resume_state_readonly(
                    &state_dir,
                    &compiled,
                    &steps,
                    &bindings,
                    opts.capacity,
                    None,
                )
            };

            fs::write(dir.join("contexts.jsonl"), b"{\"id\":1}\n").ok()?;
            assert!(matches!(
                check(),
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::Io {
                        op: symbiote_runtime::StoreIoOp::OpenFile,
                        kind: symbiote_runtime::StoreIoErrorKind::NotFound,
                    }
                )))
            ));
            fs::remove_file(dir.join("contexts.jsonl")).ok()?;

            fs::create_dir(dir.join("contexts.jsonl")).ok()?;
            assert!(matches!(check(), Err(AppError::Runtime(_))));
            fs::remove_dir(dir.join("contexts.jsonl")).ok()?;

            fs::write(dir.join("plan_bindings.json"), b"{}").ok()?;
            assert!(matches!(check(), Err(AppError::Runtime(_))));
            fs::remove_file(dir.join("plan_bindings.json")).ok()?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o111)).ok()?;
                let unread_res = check();
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).ok()?;
                assert!(matches!(unread_res, Err(AppError::Runtime(_))));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn classify_admitted_jobs_and_in_doubt_halt_cover_cancel_requested_and_empty_views() {
        use symbiote_petri::GuardTag;
        use symbiote_runtime::EventLogStore as _;

        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("admitted-cancel-branches").ok()?;
            let plan_path = tmp.write_plan(
                "fork.yaml",
                "tasks:\n  - id: T-A\n    title: A\n    status: pending\n  - id: T-B\n    title: B\n    status: pending\n",
            )?;
            let compiled = load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
            let make_worker = || {
                let spawner = StreamingTestSpawner {
                    polls_until_done: 100,
                    observed_bytes: Arc::new(AtomicU64::new(0)),
                    killed: Arc::new(AtomicBool::new(false)),
                    spawns: Arc::new(AtomicUsize::new(0)),
                    stdout: agy_ok("never"),
                };
                symbiote_adapter_cli::ConcurrentCliWorkerPort::with_clock(
                    symbiote_adapter_cli::CliProviderConfig::agy(),
                    spawner,
                    Arc::new(ManualClock::new()),
                    Vec::new(),
                )
            };
            let policy = symbiote_scheduler::SchedulerPolicy::new(
                Capacity::const_new::<1>(),
                symbiote_scheduler::CausalFifoRanker,
            );
            let mut coord = symbiote_runtime::Coordinator::with_context_sink(
                symbiote_runtime::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::new(),
                make_worker(),
                symbiote_runtime::DeterministicEnv::new(),
                policy,
                symbiote_context::ContextStore::new(),
                symbiote_runtime::NoopContextSink,
            );
            let check_halt = |view: symbiote_kernel::ExecutionView<'_>| {
                super::super::execution::check_normal_in_doubt_halt(view, &compiled, &mut |_| {})
            };

            // Empty view -> Ok(()).
            assert_eq!(check_halt(coord.view()), Ok(()));

            let init_ctx = symbiote_context::Context::try_new(vec!["synth".to_owned()]).ok()?;
            drop(
                coord
                    .start_session(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        compiled.workflow().clone(),
                        init_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            drop(coord.tick().ok()?);
            drop(coord.tick().ok()?);

            let recover_from =
                |snap: symbiote_runtime::EventLogSnapshot,
                 contexts: symbiote_context::ContextStore<String>| {
                    let mut store = symbiote_runtime::InMemoryEventLogStore::new();
                    for acc in snap.accepted {
                        let _ = store.persist_accepted(&acc);
                    }
                    symbiote_runtime::Coordinator::recover_with_context_sink(
                        store,
                        symbiote_atlas::InMemoryPatternCatalog::new(),
                        make_worker(),
                        symbiote_runtime::DeterministicEnv::new(),
                        policy,
                        contexts,
                        symbiote_runtime::NoopContextSink,
                    )
                    .ok()
                };
            let mut recovered =
                recover_from(coord.store().load_snapshot().ok()?, coord.contexts().clone())?;

            // In-flight job with cancel_requested == true -> Ok(()).
            drop(coord.request_cancel(JobId::const_new::<1>()).ok()?);
            assert_eq!(check_halt(coord.view()), Ok(()));

            // Synthetic InDoubt without cancel -> Ok(()).
            drop(recovered.mark_in_doubt(JobId::const_new::<1>()).ok()?);
            assert_eq!(check_halt(recovered.view()), Ok(()));

            // Synthetic InDoubt with prior cancel_requested == true -> Err(JobsInDoubt).
            let mut recovered_cancel =
                recover_from(coord.store().load_snapshot().ok()?, coord.contexts().clone())?;
            drop(recovered_cancel.mark_in_doubt(JobId::const_new::<1>()).ok()?);
            assert!(matches!(check_halt(recovered_cancel.view()), Err(AppError::JobsInDoubt(_))));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod compiled_step_summary {
    use core::str::FromStr;

    use symbiote_adapter_cli::WorkingDir;
    use symbiote_kernel::CapabilityId;
    use symbiote_petri::TransitionId;
    use symbiote_plan::{
        BoundTask, CAP_PLAN_FORK, CAP_PLAN_JOIN, JoinedLeaves, PlanStepKind, PlanTask, TaskBranch,
        TaskId, TaskStatus, TaskTitle,
    };

    use super::super::CompiledStepSummary;

    fn sample_steps() -> Option<(CompiledStepSummary, CompiledStepSummary, CompiledStepSummary)> {
        let t1 = TaskId::from_str("T-1").ok()?;
        let t2 = TaskId::from_str("T-2").ok()?;
        let t3 = TaskId::from_str("T-3").ok()?;
        let title = TaskTitle::from_str("Implement feature").ok()?;
        let branch = TaskBranch::from_str("dkubb/change/demo").ok()?;
        let plan_task = PlanTask::new(t3.clone(), title, TaskStatus::Pending)
            .with_depends_on(vec![t1.clone()])
            .with_git_branch(branch);
        let bound =
            BoundTask::try_from_plan_task(CapabilityId::const_new::<1001>(), &plan_task).ok()?;
        let wd = WorkingDir::try_new("/workspace/demo".to_owned()).ok()?;
        let leaves = JoinedLeaves::try_new(vec![t1, t2]).ok()?;

        let fork = CompiledStepSummary::PlanFork { transition_id: TransitionId::const_new::<1>() };
        let task = CompiledStepSummary::Task {
            transition_id: TransitionId::const_new::<2>(),
            task: bound,
            working_dir: wd,
        };
        let join =
            CompiledStepSummary::PlanJoin { transition_id: TransitionId::const_new::<3>(), leaves };
        Some((fork, task, join))
    }

    mod capability_id {
        use super::*;

        #[test]
        fn returns_fork_task_and_join_capabilities() {
            if let Some((fork, task, join)) = sample_steps() {
                assert_eq!(fork.capability_id(), CAP_PLAN_FORK);
                assert_eq!(task.capability_id(), CapabilityId::const_new::<1001>());
                assert_eq!(join.capability_id(), CAP_PLAN_JOIN);
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod transition_id {
        use super::*;

        #[test]
        fn returns_bound_transition_id_for_all_variants() {
            if let Some((fork, task, join)) = sample_steps() {
                assert_eq!(fork.transition_id(), TransitionId::const_new::<1>());
                assert_eq!(task.transition_id(), TransitionId::const_new::<2>());
                assert_eq!(join.transition_id(), TransitionId::const_new::<3>());
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod kind {
        use super::*;

        #[test]
        fn returns_closed_step_kind_for_all_variants() {
            if let Some((fork, task, join)) = sample_steps() {
                assert_eq!(fork.kind(), PlanStepKind::PlanFork);
                assert_eq!(task.kind(), PlanStepKind::Task);
                assert_eq!(join.kind(), PlanStepKind::PlanJoin);
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod task {
        use super::*;

        #[test]
        fn returns_some_only_for_task_variant() {
            if let Some((fork, task, join)) = sample_steps() {
                assert!(fork.task().is_none());
                assert_eq!(task.task().map(|b| b.task_id().as_str()), Some("T-3"));
                assert!(join.task().is_none());
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod joined_leaves {
        use super::*;

        #[test]
        fn returns_some_only_for_plan_join_variant() {
            if let Some((fork, task, join)) = sample_steps() {
                assert!(fork.joined_leaves().is_none());
                assert!(task.joined_leaves().is_none());
                assert_eq!(join.joined_leaves().map(|l| l.as_slice().len()), Some(2));
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod task_id {
        use super::*;

        #[test]
        fn returns_task_id_only_for_task_variant() {
            if let Some((fork, task, join)) = sample_steps() {
                assert!(fork.task_id().is_none());
                assert_eq!(task.task_id().map(TaskId::as_str), Some("T-3"));
                assert!(join.task_id().is_none());
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod title {
        use super::*;

        #[test]
        fn returns_title_only_for_task_variant() {
            if let Some((fork, task, join)) = sample_steps() {
                assert!(fork.title().is_none());
                assert_eq!(task.title().map(TaskTitle::as_str), Some("Implement feature"));
                assert!(join.title().is_none());
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod status {
        use super::*;

        #[test]
        fn returns_status_only_for_task_variant() {
            if let Some((fork, task, join)) = sample_steps() {
                assert_eq!(fork.status(), None);
                assert_eq!(task.status(), Some(TaskStatus::Pending));
                assert_eq!(join.status(), None);
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod depends_on {
        use super::*;

        #[test]
        fn returns_empty_for_fork_prereqs_for_task_and_leaves_for_join() {
            if let Some((fork, task, join)) = sample_steps() {
                assert_eq!(fork.depends_on(), []);
                assert_eq!(
                    task.depends_on().iter().map(TaskId::as_str).collect::<Vec<_>>(),
                    vec!["T-1"]
                );
                assert_eq!(
                    join.depends_on().iter().map(TaskId::as_str).collect::<Vec<_>>(),
                    vec!["T-1", "T-2"]
                );
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod git_branch {
        use super::*;

        #[test]
        fn returns_branch_only_for_task_variant() {
            if let Some((fork, task, join)) = sample_steps() {
                assert!(fork.git_branch().is_none());
                assert_eq!(task.git_branch().map(TaskBranch::as_str), Some("dkubb/change/demo"));
                assert!(join.git_branch().is_none());
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }

    mod working_dir {
        use super::*;

        #[test]
        fn returns_working_dir_only_for_task_variant() {
            if let Some((fork, task, join)) = sample_steps() {
                assert!(fork.working_dir().is_none());
                assert_eq!(task.working_dir().map(WorkingDir::as_str), Some("/workspace/demo"));
                assert!(join.working_dir().is_none());
            } else {
                assert!(sample_steps().is_some());
            }
        }
    }
}

pub(super) mod execute_plan_with_ports {
    use std::error::Error;
    use std::io;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use symbiote::{
        AppError, CatalogMode, CliCommand, CliExecutionMode, ExecutionMode, PlanCapacity,
        PlanExecutionOutput, ResumeMode, RunPlanOptions, execute_plan_with_ports, parse_cli_args,
    };
    use symbiote_adapter_cli::{
        CliTimeoutSecs, CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner,
        SpawnedProcess,
    };
    use symbiote_runtime::{ClockDrainWait, ManualClock, OsTempIdPort};
    use symbiote_scheduler::Capacity;

    use super::TempPlanDir;

    pub(crate) const PARALLEL: &str = "tests/fixtures/parallel_tasks.yaml";
    pub(crate) const DONE: &str =
        r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":["done"]}}"#;
    pub(crate) const REMEDIATE: &str = r#"{"status":"SUCCESS","structured_output":{
        "outcome":1,"context_delta":["diagnosed"],
        "expansion":{"PatternRef":{"id":"remediation","version":1}}
    }}"#;

    pub(crate) fn options(args: &[&str]) -> io::Result<RunPlanOptions> {
        match parse_cli_args(args).map_err(io::Error::other)? {
            CliCommand::RunPlan(opts) => Ok(opts),
            _ => Err(io::Error::other("expected run-plan")),
        }
    }

    pub(crate) fn gated_task(dir: &Path, tries: u8) -> io::Result<RunPlanOptions> {
        let plan = dir.join("plan.yaml");
        std::fs::write(&plan, "tasks:\n- id: T-A\n  title: A\n  status: pending\n")?;
        options(&[
            "run-plan",
            &plan.to_string_lossy(),
            "--worker-mode",
            "workspace-write",
            "--gate-cmd",
            "true",
            "--max-task-tries",
            &tries.to_string(),
            "--state-dir",
            &dir.join("state").to_string_lossy(),
        ])
    }

    #[cfg(feature = "sim")]
    pub(crate) fn check_unconfirmed_stop(
        dir: &Path,
        poll_ms: u16,
        failed_polls: usize,
        exited: bool,
        format: symbiote::OutputFormat,
    ) -> io::Result<()> {
        use std::sync::Arc;
        use symbiote::{HaltKind, OutputFormat, execute_plan_with_ports_and_warnings};
        use symbiote_adapter_cli::{LeaderPollStatus, StdProcessRunner};
        use symbiote_runtime::ClockPort as _;
        use symbiote_sim::{SimChildScript, SimProcessControlPort};

        let path = dir.join("plan.yaml");
        std::fs::write(&path, "tasks:\n- id: T-A\n  title: A\n  status: pending\n")?;
        let mut opts =
            options(&["run-plan", &path.to_string_lossy(), "--poll-ms", &poll_ms.to_string()])?;
        opts.format = format;
        let clock = Arc::new(ManualClock::new());
        let mut children = SimProcessControlPort::new();
        let mut worker = SimChildScript::completed(ProcessExit::SUCCESS, DONE, "private output");
        worker.leader_polls = [Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))].into();
        if !exited {
            worker.leader_polls.push_front(Ok(LeaderPollStatus::Running));
            worker.leader_polls.push_front(Err("private poll error".to_owned()));
        }
        let denied = io::Error::from_raw_os_error(1).to_string();
        worker.group_kill_outcomes = std::iter::repeat_n(Err(denied.clone()), 18).collect();
        worker.group_probe_outcomes =
            std::iter::repeat_n(Err("private probe".to_owned()), failed_polls).collect();
        children.push_child(worker);
        let runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            children,
            CliTimeoutSecs::MAX,
        );
        let mut warnings = Vec::new();
        let mut notices = Vec::new();
        let mut failure = None;

        let result = execute_plan_with_ports_and_warnings(
            &opts,
            runner,
            &clock,
            &OsTempIdPort::new(),
            &ClockDrainWait::new(&clock),
            &AtomicBool::new(false),
            |line| {
                assert!(!line.contains("private"));
                let event: serde_json::Value = serde_json::from_str(line).expect("progress");
                match event["event"].as_str() {
                    Some("worker_stop_unconfirmed") => notices.push(event),
                    Some("job_failed") => failure = Some(event),
                    Some("worker_telemetry") => assert!(notices.is_empty() || failure.is_some()),
                    _ => {}
                }
            },
            &mut warnings,
        );

        assert_eq!(result, Err(AppError::SessionHalted(HaltKind::Idle)));
        let ended = (u64::try_from(failed_polls).expect("polls") + 1) * u64::from(poll_ms);
        assert_eq!(clock.now().as_millis(), ended);
        let failure = failure.expect("terminal job event");
        assert_eq!(failure["failure_class"], "poll_failed");
        if failed_polls < 16 {
            assert_eq!(notices, Vec::<serde_json::Value>::new());
            assert_eq!(warnings, b"");
            assert!(failure.get("stop_unconfirmed_ms").is_none());
            assert!(failure.get("stop_note").is_none());
            return Ok(());
        }
        let first = 16 * u64::from(poll_ms);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].get("step_kind").is_none());
        assert_eq!(notices[0]["elapsed_ms"], first);
        assert_eq!(notices[0]["remaining_blocked_polls"], opts.max_blocked_polls.as_usize() - 17);
        assert_eq!(notices[0]["deadline_epoch_ms"], 3_600_000);
        assert_eq!(notices[0]["last_error"], denied);
        assert_eq!(notices[0]["answer_held"], exited);
        assert_eq!(notices[0]["exited_on_own"], exited);
        assert_eq!(failure["stop_unconfirmed_ms"], ended - first);
        assert_eq!(
            failure["stop_note"],
            format!("Worker stop was unconfirmed for {} ms.", ended - first)
        );
        let text = String::from_utf8(warnings).expect("warnings");
        if format == OutputFormat::Text {
            assert_eq!(text.lines().count(), 1);
            assert!(text.contains("Task T-A, job 1, try 1"));
            assert_eq!(text.contains("exited on its own. Its answer is held back"), exited);
            assert!(text.contains(&denied));
            assert!(text.contains("Check the process group"));
            assert!(!text.contains("private"));
        } else {
            assert_eq!(text, "");
        }
        Ok(())
    }

    #[cfg(feature = "sim")]
    #[test]
    fn reports_an_unconfirmed_stop_until_the_group_is_gone() -> io::Result<()> {
        use symbiote::OutputFormat::{Json, Text};
        let dir = TempPlanDir::new("stop")?;
        check_unconfirmed_stop(&dir.path, 50, 2, true, Text)?;
        check_unconfirmed_stop(&dir.path, 50, 16, true, Text)?;
        check_unconfirmed_stop(&dir.path, 50, 24, false, Text)?;
        check_unconfirmed_stop(&dir.path, 50, 24, true, Json)
    }

    /// Bound to `spec/features/app.feature` (`@APP-54`).
    #[cfg(feature = "sim")]
    pub(crate) fn check_gate_notice(
        dir: &Path,
        polls: usize,
        format: symbiote::OutputFormat,
    ) -> io::Result<()> {
        use std::sync::Arc;
        use symbiote::{HaltKind, OutputFormat, execute_plan_with_ports_and_warnings};
        use symbiote_adapter_cli::{ExitCode, LeaderPollStatus, StdProcessRunner};
        use symbiote_runtime::ClockPort as _;
        use symbiote_sim::{SimChildScript, SimProcessControlPort};

        let mut opts = gated_task(dir, 2)?;
        opts.format = format;
        opts.state_dir = None;
        opts.task_timeout = Some("PT1S".parse().expect("limit"));
        opts.poll_ms = symbiote::PollIntervalMs::const_new::<60_000>();
        let clock = Arc::new(ManualClock::new());
        let mut children = SimProcessControlPort::new();
        let work = SimChildScript::completed(ProcessExit::SUCCESS, DONE, "");
        children.push_child(work.clone());
        children.push_child(SimChildScript::completed(
            ProcessExit::Exited(ExitCode::new(1)),
            "",
            "",
        ));
        children.push_child(work);
        let mut gate = SimChildScript::completed(ProcessExit::SUCCESS, "private output", "");
        gate.leader_polls = [
            Err("private poll error".to_owned()),
            Ok(LeaderPollStatus::Running),
            Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS)),
        ]
        .into();
        gate.group_kill_outcomes =
            std::iter::repeat_n(Err("private kill".to_owned()), 16).collect();
        gate.group_probe_outcomes =
            std::iter::repeat_n(Err("private probe".to_owned()), polls).collect();
        children.push_child(gate);
        let runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            children,
            CliTimeoutSecs::MAX,
        );
        let mut warnings = Vec::new();
        let mut notices = Vec::new();
        let mut failure = None;

        let result = execute_plan_with_ports_and_warnings(
            &opts,
            runner,
            &clock,
            &OsTempIdPort::new(),
            &ClockDrainWait::new(&clock),
            &AtomicBool::new(false),
            |line| {
                assert!(!line.contains("private"));
                let event: serde_json::Value = serde_json::from_str(line).expect("progress");
                match event["event"].as_str() {
                    Some("worker_stop_unconfirmed") => notices.push(event),
                    Some("job_failed") => failure = Some(event),
                    Some("worker_telemetry" | "task_soft_limit") => assert_ne!(event["job_id"], 4),
                    _ => {}
                }
            },
            &mut warnings,
        );

        assert_eq!(result, Err(AppError::SessionHalted(HaltKind::Idle)));
        let failure = failure.expect("gate failed");
        assert_eq!(failure["job_id"], 4);
        if polls < 16 {
            assert_eq!(notices, Vec::<serde_json::Value>::new());
            assert_eq!(warnings, b"");
            assert!(failure.get("stop_unconfirmed_ms").is_none());
            return Ok(());
        }
        let first = &notices[0];
        assert_eq!(first["task_id"], "T-A");
        assert_eq!(first["try_number"], 2);
        assert_eq!(first["job_id"], 4);
        assert_eq!(first["step_kind"], "gate");
        assert_eq!(first["reason"], "poll_failed");
        assert_eq!(first["last_error"], "process stop I/O failed");
        assert_eq!(first["hard_limit"], "PT1S");
        assert_eq!(first["elapsed_ms"], 700);
        assert_eq!(first["remaining_blocked_polls"], opts.max_blocked_polls.as_usize() - 15);
        let waits = notices.iter().map(|n| n["stop_unconfirmed_ms"].as_u64().expect("wait"));
        assert_eq!(waits.collect::<Vec<_>>(), [0, 10_000, 30_000]);
        let waited = clock.now().as_millis() - first["elapsed_ms"].as_u64().expect("elapsed");
        assert_eq!(failure["stop_unconfirmed_ms"], waited);
        assert_eq!(failure["stop_note"], format!("Gate stop was unconfirmed for {waited} ms."));
        let text = String::from_utf8(warnings).expect("warnings");
        if format == OutputFormat::Text {
            assert_eq!(text.lines().count(), notices.len());
            for line in text.lines() {
                assert!(line.contains("Task T-A, job 4, try 2"));
                assert!(line.contains("gate processes"));
                assert!(!line.contains("worker"));
                assert!(!line.contains("private"));
            }
        } else {
            assert_eq!(text, "");
        }
        Ok(())
    }

    #[cfg(feature = "sim")]
    #[test]
    fn warns_only_after_the_gate_exhausts_stop_attempts() -> io::Result<()> {
        use symbiote::OutputFormat::{Json, Text};
        let dir = TempPlanDir::new("gate-stop")?;
        check_gate_notice(&dir.path, 3, Text)?;
        check_gate_notice(&dir.path, 630, Text)?;
        check_gate_notice(&dir.path, 630, Json)
    }

    /// Use the production runner with a virtual clock and scripted children. The first
    /// worker succeeds, the gate times out, and the second worker reaches its limit.
    #[cfg(feature = "sim")]
    pub(crate) fn check_runner_limits(dir: &Path, seconds: u16, late_poll: bool) -> io::Result<()> {
        use std::sync::Arc;
        use symbiote::{execute_plan_with_spawner_and_clock, plan_process_runner};
        use symbiote_adapter_cli::StdProcessRunner;
        use symbiote_runtime::{ClockPort as _, SystemClock};
        use symbiote_sim::{SimChildScript, SimProcessControlPort};

        let mut opts = gated_task(dir, 2)?;
        let limit = format!("PT{seconds}S").parse::<symbiote::TaskTimeout>().expect("timeout");
        opts.task_timeout = Some(limit);
        opts.poll_ms = symbiote::PollIntervalMs::const_new::<60_000>();
        let clock = Arc::new(ManualClock::new());
        let mut children = SimProcessControlPort::new();
        children.push_child(SimChildScript::completed(ProcessExit::SUCCESS, DONE, ""));
        children.push_child(SimChildScript::running());
        let mut worker = SimChildScript::running();
        if !late_poll {
            worker.finalize_outcomes.push_back(Err("stop confirmation pending".to_owned()));
        }
        children.push_child(worker);
        children.push_child(SimChildScript::completed(ProcessExit::SUCCESS, "", ""));
        let ceiling = plan_process_runner(opts.execution_mode, SystemClock::new()).timeout();
        assert_eq!(ceiling.as_u16(), 3_600);
        let runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            children.clone(),
            ceiling,
        );
        let mut events = Vec::new();
        let hard_ms = u64::from(seconds) * 1_000;

        let result = execute_plan_with_spawner_and_clock(
            &opts,
            runner,
            Arc::clone(&clock),
            |wait| {
                if late_poll && children.spawn_count() == 3 {
                    let _ = clock.advance_millis(hard_ms);
                } else {
                    let _ = clock.advance(wait);
                }
            },
            |line| {
                let event: serde_json::Value = serde_json::from_str(line).expect("progress");
                if event["event"] == "task_soft_limit" || event["failure_class"] == "timed_out" {
                    events.push((clock.now().as_millis(), event));
                }
            },
        );

        let PlanExecutionOutput::Executed(summary) = result.map_err(io::Error::other)? else {
            return Err(io::Error::other("expected a run"));
        };
        let confirmed_at = 2 * hard_ms + if late_poll { 0 } else { 50 };
        assert_eq!(clock.now().as_millis(), confirmed_at);
        let specs = children.recorded_specs();
        assert_eq!(
            specs.iter().map(|s| s.program.as_str()).collect::<Vec<_>>(),
            ["agy", "true", "agy", "true"]
        );
        let prompt = format!("{}\n{}", specs[2].args.as_slice().join(" "), specs[2].stdin.as_str());
        assert!(
            prompt
                .contains(&format!("gate_failed task=T-A try=1/2 exit=timed_out timeout={limit}"))
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, hard_ms + if late_poll { hard_ms } else { hard_ms / 2 });
        assert_eq!(events[0].1["event"], "task_soft_limit");
        assert_eq!(events[0].1["try_number"], 2);
        assert_eq!(events[0].1["hard_limit"], limit.to_string());
        assert_eq!(events[1].0, confirmed_at);
        assert_eq!(events[1].1["event"], "job_succeeded");
        assert_eq!(events[1].1["failure_class"], "timed_out");
        let notice = format!(
            "Worker 3 timed out at the hard limit (--task-timeout {limit}) without reporting done. Work may be unfinished."
        );
        assert_eq!(events[1].1["diagnostic"], notice);
        assert_eq!(
            summary.final_context.items()[3..],
            [notice, "gate_passed task=T-A try=2/2 commands=1".to_owned()]
        );
        Ok(())
    }

    #[cfg(feature = "sim")]
    #[test]
    fn wakes_the_runner_at_the_gate_deadline_before_the_next_poll() -> io::Result<()> {
        let dir = TempPlanDir::new("gate-deadline")?;
        check_runner_limits(&dir.path, 1, false)
    }

    #[cfg(feature = "sim")]
    #[test]
    fn warns_before_the_result_when_one_poll_crosses_both_limits() -> io::Result<()> {
        let dir = TempPlanDir::new("late-poll")?;
        check_runner_limits(&dir.path, 600, true)
    }

    #[cfg(feature = "sim")]
    pub(crate) fn check_timeout_feedback(
        dir: &Path,
        seconds: u16,
        finishes: bool,
        passes: bool,
    ) -> io::Result<()> {
        use std::sync::Arc;
        use symbiote::HaltKind;
        use symbiote_adapter_cli::{ExitCode, StdProcessRunner};
        use symbiote_sim::{SimChildScript, SimProcessControlPort};

        let mut opts = gated_task(dir, 2)?;
        let limit = format!("PT{seconds}S").parse::<symbiote::TaskTimeout>().expect("limit");
        opts.task_timeout = Some(limit);
        opts.poll_ms = symbiote::PollIntervalMs::const_new::<60_000>();
        let clock = Arc::new(ManualClock::new());
        let mut children = SimProcessControlPort::new();
        let refusal = SimChildScript::completed(
            ProcessExit::Exited(ExitCode::new(1)),
            "missing change",
            "fix foo.rs",
        );
        children.push_child(SimChildScript::running());
        children.push_child(refusal.clone());
        children.push_child(if finishes {
            SimChildScript::completed(ProcessExit::SUCCESS, DONE, "")
        } else {
            SimChildScript::running()
        });
        children.push_child(if passes {
            SimChildScript::completed(ProcessExit::SUCCESS, "", "")
        } else {
            refusal
        });
        let run = |opts: &RunPlanOptions| {
            let runner = StdProcessRunner::with_clock_control_and_timeout(
                Arc::clone(&clock),
                children.clone(),
                CliTimeoutSecs::MAX,
            );
            execute_plan_with_ports(
                opts,
                runner,
                &clock,
                &OsTempIdPort::new(),
                &ClockDrainWait::new(&clock),
                &AtomicBool::new(false),
                |_| {},
            )
        };

        let result = run(&opts);

        let notice = format!(
            "Worker 1 timed out at the hard limit (--task-timeout {limit}) without reporting done. Work may be unfinished."
        );
        let feedback = "gate_failed task=T-A try=1/2 cmd=`true` exit=code_1\nstderr:\nfix foo.rs\nstdout:\nmissing change";
        if passes {
            let PlanExecutionOutput::Executed(summary) = result.map_err(io::Error::other)? else {
                return Err(io::Error::other("expected a run"));
            };
            assert_eq!(summary.final_context.items()[1..3], [notice.clone(), feedback.to_owned()]);
            assert_eq!(summary.final_context.items()[4], "gate_passed task=T-A try=2/2 commands=1");
        } else {
            let error = if finishes {
                AppError::SessionHalted(HaltKind::Stuck)
            } else {
                AppError::InvalidConfig {
                    field: "max_task_tries",
                    detail: format!(
                        "Task `T-A` reached its last try (2). The worker timed out (--task-timeout {limit}) and the gate rejected the work."
                    ),
                }
            };
            assert_eq!(result, Err(error.clone()));
            opts.resume = ResumeMode::Resume;
            opts.task_timeout = None;
            assert_eq!(run(&opts), Err(error));
        }
        let specs = children.recorded_specs();
        assert_eq!(
            specs.iter().map(|s| s.program.as_str()).collect::<Vec<_>>(),
            ["agy", "true", "agy", "true"]
        );
        let prompt = format!("{}\n{}", specs[2].args.as_slice().join(" "), specs[2].stdin.as_str());
        assert!(prompt.contains("Attempt: 2 of 2."));
        assert!(prompt.contains("continue from where the previous worker stopped"));
        assert!(prompt.contains(&notice));
        assert!(prompt.contains(&feedback.replace('\n', "\\n")));
        Ok(())
    }

    /// Bound to `spec/features/app.feature` (`@APP-52`).
    #[cfg(feature = "sim")]
    #[test]
    fn continues_the_work_with_gate_feedback_after_a_timeout() -> io::Result<()> {
        check_timeout_feedback(&TempPlanDir::new("feedback")?.path, 4, true, true)
    }

    #[cfg(feature = "sim")]
    #[test]
    fn reports_only_the_final_attempts_timeout_on_exhaustion_and_resume() -> io::Result<()> {
        for finishes in [true, false] {
            check_timeout_feedback(&TempPlanDir::new("exhausted")?.path, 4, finishes, false)?;
        }
        Ok(())
    }

    #[cfg(feature = "sim")]
    pub(crate) fn check_silent_expansion(idle_secs: u16) -> io::Result<()> {
        use std::sync::Arc;
        use symbiote::{HaltKind, execute_plan_with_spawner_and_clock};
        use symbiote_adapter_cli::StdProcessRunner;
        use symbiote_runtime::ClockPort as _;
        use symbiote_sim::{SimChildScript, SimProcessControlPort};

        let opts = options(&[
            "run-plan",
            PARALLEL,
            "--catalog",
            "starter",
            "--poll-ms",
            "60000",
            "--task-timeout",
            &format!("PT{}S", idle_secs + 1),
            "--liveness-timeout-secs",
            &idle_secs.to_string(),
        ])?;
        let clock = Arc::new(ManualClock::new());
        let mut children = SimProcessControlPort::new();
        children.push_child(SimChildScript::completed(ProcessExit::SUCCESS, REMEDIATE, ""));
        children.push_child(SimChildScript::completed(ProcessExit::SUCCESS, DONE, ""));
        children.push_child(SimChildScript::running());
        let runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            children.clone(),
            CliTimeoutSecs::MAX,
        );
        let mut messages = Vec::new();

        let result = execute_plan_with_spawner_and_clock(
            &opts,
            runner,
            Arc::clone(&clock),
            |wait| {
                let _ = clock.advance(wait);
            },
            |line| {
                let event: serde_json::Value = serde_json::from_str(line).expect("progress");
                if matches!(event["event"].as_str(), Some("task_soft_limit" | "job_failed")) {
                    messages.push(event);
                }
            },
        );

        assert_eq!(result, Err(AppError::SessionHalted(HaltKind::Idle)));
        assert_eq!(children.spawn_count(), 3);
        assert_eq!(clock.now().as_millis(), u64::from(idle_secs) * 1_000);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["failure_class"], "liveness_timed_out");
        assert_eq!(
            messages[0]["diagnostic"],
            format!("local CLI subprocess produced no activity for {idle_secs}s")
        );
        Ok(())
    }

    #[cfg(feature = "sim")]
    #[test]
    fn stops_a_silent_expansion_at_its_idle_limit_without_a_task_warning() -> io::Result<()> {
        check_silent_expansion(2)
    }

    /// Record the timeout and budget for each scripted process without launching a provider.
    struct RecordingSpawner<'a> {
        replies: std::slice::Iter<'a, &'static str>,
        budgets: &'a mut Vec<(u16, u64)>,
    }

    impl ProcessSpawner for RecordingSpawner<'_> {
        type Handle = Completed;

        fn spawn(&mut self, _: &CommandSpec) -> Result<Completed, ProcessError> {
            Err(ProcessError::NoScriptedResponse)
        }

        fn spawn_with_budget(
            &mut self,
            _: &CommandSpec,
            timeout: CliTimeoutSecs,
            budget_ms: u64,
        ) -> Result<Completed, ProcessError> {
            self.budgets.push((timeout.as_u16(), budget_ms));
            let stdout = self.replies.next().ok_or(ProcessError::NoScriptedResponse)?;
            Ok(Completed(Some(ProcessOutput::new(ProcessExit::SUCCESS, *stdout, ""))))
        }
    }

    struct Completed(Option<ProcessOutput>);

    impl SpawnedProcess for Completed {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(self.0.take())
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    pub(crate) fn run(
        opts: &RunPlanOptions,
        replies: &[&'static str],
        budgets: &mut Vec<(u16, u64)>,
    ) -> Result<PlanExecutionOutput, AppError> {
        let clock = ManualClock::new();
        execute_plan_with_ports(
            opts,
            RecordingSpawner { replies: replies.iter(), budgets },
            &clock,
            &OsTempIdPort::new(),
            &ClockDrainWait::new(&clock),
            &AtomicBool::new(false),
            |_| {},
        )
    }

    /// Direct callers can combine options that the CLI parser would reject.
    pub(crate) fn check_preflight(capacity: Capacity, excess: Capacity) -> io::Result<()> {
        let mut opts = options(&["run-plan", PARALLEL, "--capacity", "64", "--dry-run"])?;
        let mut budgets = Vec::new();
        let dry = run(&opts, &[], &mut budgets).map_err(io::Error::other)?;
        assert!(matches!(dry, PlanExecutionOutput::DryRun(s) if s.capacity.as_u16() == 64));

        opts.capacity = PlanCapacity::Explicit(capacity);
        let write =
            RunPlanOptions { worker_mode: CliExecutionMode::WorkspaceWrite, ..opts.clone() };
        for (invalid, expected) in [
            (RunPlanOptions { resume: ResumeMode::Resume, ..opts.clone() }, "resume"),
            (RunPlanOptions { catalog: CatalogMode::Starter, ..write.clone() }, "catalog"),
            (
                RunPlanOptions { capacity: PlanCapacity::Explicit(excess), ..opts.clone() },
                "capacity",
            ),
            (write, "working_dir"),
            (options(&["run-plan", PARALLEL, "--gate-cmd", "./check"])?, "gate_cmd"),
        ] {
            let result = run(&invalid, &[], &mut budgets);
            assert!(
                matches!(result, Err(AppError::InvalidConfig { field, .. }) if field == expected),
                "expected {expected}, got {result:?}"
            );
        }
        opts.execution_mode = ExecutionMode::Execute;
        opts.resume = ResumeMode::Resume;
        assert_eq!(
            run(&opts, &[], &mut budgets),
            Err(AppError::MissingConfig("--state-dir (required with --resume)"))
        );
        let missing = options(&["run-plan", "tests/fixtures/missing-plan.yaml"])?;
        assert!(matches!(
            run(&missing, &[], &mut budgets),
            Err(AppError::Io { operation: "open plan file", .. })
        ));
        assert_eq!(budgets, []);
        Ok(())
    }

    #[test]
    fn gives_both_tasks_and_their_read_only_expansion_an_hour() -> Result<(), Box<dyn Error>> {
        let opts = options(&["run-plan", PARALLEL, "--catalog", "starter"])?;
        let mut budgets = Vec::new();
        let output = run(&opts, &[REMEDIATE, DONE, DONE], &mut budgets)?;
        assert!(
            matches!(output, PlanExecutionOutput::Executed(s) if s.splices_admitted.as_usize() == 1)
        );
        assert_eq!(budgets, [(3600, 3_600_000); 3]);
        Ok(())
    }

    #[test]
    fn gives_each_task_and_gate_one_hour_and_skips_completed_work_on_resume()
    -> Result<(), Box<dyn Error>> {
        let dir = TempPlanDir::new("gated-task")?;
        let mut opts = gated_task(&dir.path, 2)?;
        let mut budgets = Vec::new();
        let output = run(&opts, &[DONE, ""], &mut budgets)?;
        assert!(
            matches!(output, PlanExecutionOutput::Executed(s) if s.state_dir == opts.state_dir)
        );
        assert_eq!(budgets, [(3600, 3_600_000); 2]);

        opts.resume = ResumeMode::Resume;
        budgets.clear();
        let resumed = run(&opts, &[], &mut budgets)?;
        assert!(
            matches!(resumed, PlanExecutionOutput::Executed(s) if s.resume == ResumeMode::Resume)
        );
        assert_eq!(budgets, []);
        Ok(())
    }

    #[test]
    fn checks_mode_conflicts_and_the_capacity_boundary_before_dispatch() -> std::io::Result<()> {
        check_preflight(Capacity::const_new::<2>(), Capacity::const_new::<65>())
    }
}

mod execute_plan_with_ports_tests {
    use core::num::NonZeroU32;
    use core::sync::atomic::AtomicBool;
    use symbiote_runtime::{
        ClockPort as _, DrainWaitKind, DrainWaitPort as _, EpochMillis, ManualClock,
        ManualDrainWait, ManualTempIdPort, MonotonicInstant,
    };

    use super::*;

    struct DelayedCompleteHandle {
        polls_before_done: usize,
        stdout: String,
    }

    impl SpawnedProcess for DelayedCompleteHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            if self.polls_before_done > 0 {
                self.polls_before_done -= 1;
                return Ok(None);
            }
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, self.stdout.clone(), String::new())))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    struct DelayedCompleteSpawner {
        polls_before_done: usize,
        stdout: String,
    }

    impl ProcessSpawner for DelayedCompleteSpawner {
        type Handle = DelayedCompleteHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Ok(DelayedCompleteHandle {
                polls_before_done: self.polls_before_done,
                stdout: self.stdout.clone(),
            })
        }
    }

    #[test]
    fn drives_durable_fresh_drain_and_resume_with_injected_clock_temp_id_and_drain_wait() {
        let checked = (|| -> Option<()> {
            let root = TempPlanDir::new("plan-ports-seam").ok()?;
            let plan_file = root.path.join("plan.yaml");
            fs::write(
                &plan_file,
                concat!(
                    "tasks:\n",
                    "  - id: T-1\n",
                    "    title: First\n",
                    "    status: pending\n",
                    "    depends_on: []\n",
                    "  - id: T-2\n",
                    "    title: Second\n",
                    "    status: pending\n",
                    "    depends_on:\n",
                    "      - T-1\n",
                ),
            )
            .ok()?;
            let state_dir = root.path.join("state");
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(1_700_000_000_000),
            ));
            let temp_id = Arc::new(
                ManualTempIdPort::new(&root.path, NonZeroU32::MIN.saturating_add(88))
                    .with_initial_seq(100),
            );
            let drain_wait = Arc::new(ManualDrainWait::new(Arc::clone(&clock)));
            let interrupt = AtomicBool::new(false);

            let agy_ok = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["step-done"] }
            })
            .to_string();

            // 1. Fresh durable run hitting tick budget while T-1 is in flight -> enters DrainOnly
            //    and exercises both BlockedPoll (or WorkerDrain) waits through ManualDrainWait.
            let mut fresh_opts =
                base_options(PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?);
            fresh_opts.capacity = crate::PlanCapacity::Explicit(Capacity::const_new::<1>());
            fresh_opts.state_dir =
                Some(StateDirPath::try_new(state_dir.to_str()?.to_owned()).ok()?);
            fresh_opts.max_ticks = crate::MaxTicks::const_new::<3>();
            fresh_opts.poll_ms = crate::PollIntervalMs::const_new::<25>();
            fresh_opts.max_blocked_polls = crate::MaxBlockedPolls::const_new::<16>();
            let first = execute_plan_with_ports(
                &fresh_opts,
                DelayedCompleteSpawner { polls_before_done: 2, stdout: agy_ok.clone() },
                clock.as_ref(),
                temp_id.as_ref(),
                drain_wait.as_ref(),
                &interrupt,
                |_| {},
            );
            assert!(
                matches!(
                    first,
                    Err(AppError::TickBudgetExceeded {
                        resumability: crate::BudgetStopResumability::Resumable,
                        ..
                    })
                ),
                "unexpected first outcome: {first:?}"
            );
            // Logs (2) + plan_bindings.json (1) + artifacts (at least 2) all used ManualTempIdPort.
            let seq_after_fresh = temp_id.peek_next_seq();
            assert!(seq_after_fresh >= 105, "expected temp_id seq >= 105, got {seq_after_fresh}");
            assert!(
                drain_wait.wait_count(DrainWaitKind::WorkerDrain) >= 1,
                "expected at least 1 WorkerDrain wait during budget drain"
            );
            assert_eq!(clock.now().as_millis(), drain_wait.total_waited_millis());

            // 2. Resume with execute_plan_with_spawner_clock_and_temp_id -> completes T-2.
            let resume_opts = RunPlanOptions {
                resume: crate::ResumeMode::Resume,
                max_ticks: crate::MaxTicks::const_new::<32>(),
                ..fresh_opts
            };
            let resumed = execute_plan_with_spawner_clock_and_temp_id(
                &resume_opts,
                DelayedCompleteSpawner { polls_before_done: 1, stdout: agy_ok },
                Arc::clone(&clock),
                Arc::clone(&temp_id),
                |d| drain_wait.wait(DrainWaitKind::BlockedPoll, d),
                |_| {},
            )
            .ok()?;
            assert!(matches!(resumed, PlanExecutionOutput::Executed(_)));
            assert!(drain_wait.wait_count(DrainWaitKind::BlockedPoll) >= 1);
            assert!(temp_id.peek_next_seq() > seq_after_fresh);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn completes_solo_plan_during_budget_drain_instead_of_returning_budget_exceeded() {
        let checked = (|| -> Option<()> {
            let root = TempPlanDir::new("plan-complete-during-budget-drain").ok()?;
            let plan_file = root.path.join("solo.yaml");
            fs::write(&plan_file, "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n").ok()?;
            let state_dir = root.path.join("state");
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(1_700_000_000_000),
            ));
            let temp_id = Arc::new(
                ManualTempIdPort::new(&root.path, NonZeroU32::MIN.saturating_add(89))
                    .with_initial_seq(1),
            );
            let drain_wait = Arc::new(ManualDrainWait::new(Arc::clone(&clock)));
            let interrupt = AtomicBool::new(false);
            let agy_ok = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["solo-done"] }
            })
            .to_string();

            let mut opts = base_options(PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?);
            opts.capacity = crate::PlanCapacity::Explicit(Capacity::const_new::<2>());
            opts.state_dir = Some(StateDirPath::try_new(state_dir.to_str()?.to_owned()).ok()?);
            opts.max_ticks = crate::MaxTicks::const_new::<2>();
            opts.poll_ms = crate::PollIntervalMs::const_new::<1>();
            opts.max_blocked_polls = crate::MaxBlockedPolls::const_new::<32>();

            let outcome = execute_plan_with_ports(
                &opts,
                DelayedCompleteSpawner { polls_before_done: 1, stdout: agy_ok },
                clock.as_ref(),
                temp_id.as_ref(),
                drain_wait.as_ref(),
                &interrupt,
                |_| {},
            );
            assert!(
                matches!(outcome, Ok(PlanExecutionOutput::Executed(_))),
                "solo task completing during budget drain must return Executed, got: {outcome:?}"
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn prepare_plan_execution_rejects_overlapping_concurrent_write_workdirs() {
        let checked = (|| -> Option<()> {
            let root = TempPlanDir::new("plan-overlapping-write-workdirs").ok()?;
            let plan_file = root.path.join("parallel.yaml");
            fs::write(
                &plan_file,
                "tasks:\n- id: T-1\n  title: First\n  status: pending\n- id: T-2\n  title: Second\n  status: pending\n",
            )
            .ok()?;
            let clock = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                EpochMillis::from_millis(1_700_000_000_000),
            ));
            let temp_id = Arc::new(
                ManualTempIdPort::new(&root.path, NonZeroU32::MIN.saturating_add(90))
                    .with_initial_seq(1),
            );
            let drain_wait = Arc::new(ManualDrainWait::new(Arc::clone(&clock)));
            let interrupt = AtomicBool::new(false);

            let mut opts = base_options(PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?);
            opts.capacity = crate::PlanCapacity::Explicit(Capacity::const_new::<2>());
            opts.worker_mode = CliExecutionMode::WorkspaceWrite;

            let outcome = execute_plan_with_ports(
                &opts,
                DelayedCompleteSpawner { polls_before_done: 1, stdout: String::new() },
                clock.as_ref(),
                temp_id.as_ref(),
                drain_wait.as_ref(),
                &interrupt,
                |_| {},
            );
            assert!(
                matches!(outcome, Err(AppError::InvalidConfig { .. })),
                "concurrent workspace-write tasks sharing a workdir must fail closed, got: {outcome:?}"
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn started_session_and_workflow_returns_none_for_non_session_started_head_and_err_mappers() {
        let non_started =
            symbiote_kernel::Fact::AdmissionsPaused { session: None, causes: Vec::new() };
        assert!(super::super::started_session_and_workflow(&non_started).is_none());
        assert!(matches!(
            crate::session::store_err_to_app(symbiote_runtime::StoreError::InvalidPath(
                symbiote_runtime::StorePathError::NotARegularFile,
            )),
            AppError::Runtime(symbiote_runtime::RuntimeError::Store(_))
        ));
        assert!(matches!(
            crate::session::kernel_err_to_app(symbiote_kernel::KernelError::MissingContext(
                symbiote_context::ContextId::const_new::<1>(),
            )),
            AppError::Runtime(symbiote_runtime::RuntimeError::Kernel(_))
        ));
    }

    #[test]
    fn budget_stop_completed_releases_telemetry_signal_log_lock_before_finalization() {
        use symbiote_runtime::SignalLogStore as _;
        let checked = (|| -> Option<()> {
            let tmp = TempPlanDir::new("budget-stop-lock-release").ok()?;
            let plan_path = tmp.write_plan(
                "single.yaml",
                "tasks:\n- id: T-ONE\n  title: One task\n  status: pending\n",
            )?;
            let state_path = tmp.path.join("state");
            let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
            let log_path = state_path.join(symbiote_runtime::BABL_SIGNAL_LOG_FILE_NAME);

            let clock = Arc::new(ManualClock::at_epoch(
                symbiote_runtime::MonotonicInstant::ZERO,
                EpochMillis::from_millis(1_700_000_000_000),
            ));
            let temp_id = Arc::new(
                ManualTempIdPort::new(&tmp.path, NonZeroU32::MIN.saturating_add(91))
                    .with_initial_seq(1),
            );
            let drain_wait = Arc::new(ManualDrainWait::new(Arc::clone(&clock)));
            let interrupt = AtomicBool::new(false);

            let mut opts = base_options(plan_path);
            opts.state_dir = Some(state_dir);
            // Tick 1: CreateJob, Tick 2: JobSubmitted -> enters LoopMode::Draining(Tick(2)).
            // Worker finishes during drain and WorkflowCompleted transitions into
            // finish_budget_stop_dyn -> BudgetStopDisposition::Completed -> finalize_plan_summary_dyn.
            opts.max_ticks = MaxTicks::const_new::<2>();

            let clock_for_cb = Arc::clone(&clock);
            let log_path_for_cb = log_path.clone();
            let mut saw_completed_event = false;
            let mut reopen_during_finalize: Option<Result<usize, String>> = None;

            let agy_ok = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["step-done"] }
            })
            .to_string();

            let output = execute_plan_with_ports(
                &opts,
                DelayedCompleteSpawner { polls_before_done: 1, stdout: agy_ok },
                clock.as_ref(),
                temp_id.as_ref(),
                drain_wait.as_ref(),
                &interrupt,
                |line| {
                    if line.contains("\"event\":\"job_submitted\"") {
                        let _ = clock_for_cb.advance(core::time::Duration::from_secs(70));
                    }
                    if line.contains("\"event\":\"completed\"") {
                        saw_completed_event = true;
                        reopen_during_finalize = Some(
                            symbiote_runtime::FileSignalLogStore::open(&log_path_for_cb)
                                .map(|store| store.signal_log().len())
                                .map_err(|err| err.to_string()),
                        );
                    }
                },
            );
            assert!(output.is_ok(), "expected Completed on budget-stop drain, got {output:?}");
            let Ok(PlanExecutionOutput::Executed(summary)) = output else {
                return None;
            };
            assert_eq!(summary.task_count.as_usize(), 1);
            assert!(saw_completed_event, "expected completed NDJSON event during finalization");
            assert_eq!(
                reopen_during_finalize,
                Some(Ok(1)),
                "finish_budget_stop_dyn must release FileSignalLogStore exclusive lock before finalize_plan_summary_dyn"
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

pub(super) mod failure_retries {
    use super::*;
    use core::sync::atomic::AtomicBool;
    use symbiote::SyncRunnerSpawner;
    use symbiote_adapter_cli::{CliFailureClass, CliTimeoutSecs, ExitCode};
    use symbiote_runtime::{ClockPort as _, EpochMillis, ManualClock, MonotonicInstant};

    const SINGLE: &str = "tasks:\n- id: T-A\n  title: Work\n  status: pending\n";
    const PARALLEL: &str = "tasks:\n- id: T-A\n  title: First\n  status: pending\n- id: T-B\n  title: Second\n  status: pending\n";

    fn fixture(dir: &Path, plan: &str) -> io::Result<RunPlanOptions> {
        let path = dir.join("tasks.yaml");
        fs::write(&path, plan)?;
        super::execute_plan_with_ports::options(&[
            "run-plan",
            &path.to_string_lossy(),
            "--state-dir",
            &dir.join("state").to_string_lossy(),
            "--capacity",
            "2",
        ])
    }

    fn run(
        opts: &RunPlanOptions,
        runner: &mut FakeProcessRunner,
        retries: &mut Vec<Value>,
    ) -> Result<PlanExecutionOutput, AppError> {
        let clock = ManualClock::new();
        execute_plan_with_spawner_and_clock(
            opts,
            SyncRunnerSpawner(runner),
            &clock,
            |duration| {
                let _ = clock.advance(duration);
                assert!(clock.now().as_millis() <= 150_000);
            },
            |line| {
                let value: Value = serde_json::from_str(line).expect("progress");
                if matches!(value["event"].as_str(), Some("job_retried" | "retry_limit_reached")) {
                    retries.push(value);
                }
            },
        )
    }

    pub(crate) fn check_resume_after_signal(dir: &Path, wait_ms: u64) -> io::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        use symbiote_kernel::Fact;
        use symbiote_runtime::{FileEventLogStore, ManualClock};

        // T-A holds the only slot at the signal, so T-B has yet to start.
        let mut opts = fixture(dir, PARALLEL)?;
        opts.capacity = PlanCapacity::Explicit(Capacity::const_new::<1>());
        opts.max_blocked_polls = MaxBlockedPolls::const_new::<3>();
        let clock = ManualClock::new();
        let interrupt = AtomicBool::new(false);
        let stopped = symbiote::execute_plan_with_spawner_clock_and_interrupt(
            &opts,
            HangingSpawner,
            &clock,
            &interrupt,
            |_| {
                let _ = clock.advance(Duration::from_millis(wait_ms));
                interrupt.store(true, Ordering::Release);
            },
            |_| {},
        );
        assert_eq!(
            stopped,
            Err(AppError::Interrupted {
                resumability: crate::InterruptResumability::Clean(
                    BudgetStopResumability::Resumable
                )
            })
        );
        let log = FileEventLogStore::load_snapshot_readonly(dir.join("state")).expect("event log");
        assert!(!log.accepted.iter().any(|e| matches!(
            e.payload(),
            Fact::AdmissionsPaused { .. } | Fact::CancelRequested { .. } | Fact::JobFailed { .. }
        )));

        opts.resume = ResumeMode::Resume;
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(agy_ok("second"));
        runner.push_stdout(agy_ok("first"));
        let resumed = run(&opts, &mut runner, &mut Vec::new());
        let Ok(PlanExecutionOutput::Executed(summary)) = resumed else {
            return Err(io::Error::other(format!("resume: {resumed:?}")));
        };
        assert_eq!(runner.recorded().len(), 2);
        assert!(runner.recorded()[0].args.as_slice().join(" ").contains("T-B"));
        assert!(runner.recorded()[1].args.as_slice().join(" ").contains("T-A"));
        assert_eq!(&summary.final_context.items()[1..], ["first", "second"]);
        Ok(())
    }

    pub(crate) fn check_budget(dir: &Path, ticks: usize, delta: &str) -> io::Result<()> {
        let mut opts = fixture(dir, SINGLE)?;
        opts.max_ticks = MaxTicks::try_from_usize(ticks).expect("tick limit");
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout("");
        runner.push_stdout(agy_ok(delta));
        let clock = ManualClock::new();
        let mut events = Vec::new();
        let stopped = execute_plan_with_spawner_and_clock(
            &opts,
            SyncRunnerSpawner(&mut runner),
            &clock,
            |duration| {
                let _ = clock.advance(duration);
            },
            |line| events.push(serde_json::from_str::<Value>(line).expect("progress")),
        );
        assert_eq!(
            stopped,
            Err(AppError::TickBudgetExceeded {
                limit: opts.max_ticks,
                resumability: BudgetStopResumability::Resumable,
            })
        );
        assert_eq!(clock.now(), MonotonicInstant::ZERO);
        assert_eq!(runner.recorded().len(), 1);
        assert!(events.iter().any(|e| e["event"] == "job_failed"));
        assert_eq!(events.iter().any(|e| e["event"] == "retry_wait"), ticks == 4);
        assert!(!events.iter().any(|e| e["event"] == "halted" || e["event"] == "job_retried"));
        opts.max_ticks = MaxTicks::const_new::<32>();
        opts.resume = ResumeMode::Resume;
        let mut retries = Vec::new();
        let result = run(&opts, &mut runner, &mut retries);
        let Ok(PlanExecutionOutput::Executed(summary)) = result else {
            return Err(io::Error::other(format!("resume: {result:?}")));
        };
        assert_eq!(&summary.final_context.items()[1..], [delta]);
        assert_eq!(runner.recorded().len(), 2);
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0]["attempt"], 2);
        Ok(())
    }

    #[test]
    fn stops_at_the_tick_budget_for_a_failure_before_or_during_drain() -> io::Result<()> {
        for ticks in [2, 3, 4] {
            check_budget(&TempPlanDir::new("retry-budget")?.path, ticks, "done")?;
        }
        check_drain(&TempPlanDir::new("retry-drain")?.path, 60_000)
    }

    pub(crate) fn check_limit_during_drain(dir: &Path, invalid: &str) -> io::Result<()> {
        let mut opts = fixture(dir, PARALLEL)?;
        let mut runner = FakeProcessRunner::new();
        for _ in 0..2 {
            runner.push_stdout(invalid);
            runner.push_stdout(invalid);
            assert_eq!(
                run(&opts, &mut runner, &mut Vec::new()),
                Err(AppError::SessionHalted(HaltKind::Idle))
            );
            opts.resume = ResumeMode::Resume;
        }
        // Only the first replacement is submitted before the budget runs out.
        opts.max_ticks = MaxTicks::const_new::<1>();
        runner.push_stdout("");
        let mut notices = Vec::new();
        let result = run(&opts, &mut runner, &mut notices);

        assert_eq!(
            result,
            Err(AppError::TickBudgetExceeded {
                limit: opts.max_ticks,
                resumability: BudgetStopResumability::Resumable,
            })
        );
        assert_eq!(runner.recorded().len(), 5);
        assert_eq!(notices.len(), 3);
        assert_eq!(notices[2]["event"], "retry_limit_reached");
        assert_eq!(notices[2]["task_id"], "T-A");
        assert_eq!(notices[2]["job_id"], notices[0]["replacement_job_id"]);
        Ok(())
    }

    #[test]
    fn reports_the_third_failure_while_draining_at_the_tick_limit() -> io::Result<()> {
        check_limit_during_drain(&TempPlanDir::new("limit-drain")?.path, "refused")
    }

    pub(crate) fn check_drain(dir: &Path, poll: u16) -> io::Result<()> {
        let mut opts = fixture(dir, PARALLEL)?;
        opts.max_ticks = MaxTicks::const_new::<10>();
        opts.poll_ms = poll.to_string().parse().expect("poll");
        let clock = ManualClock::new();
        let mut starts = Vec::new();
        let mut notices = Vec::new();
        let stopped = execute_plan_with_spawner_and_clock(
            &opts,
            Siblings { clock: &clock, starts: &mut starts },
            &clock,
            |duration| {
                let _ = clock.advance(duration);
            },
            |line| {
                let event: Value = serde_json::from_str(line).expect("progress");
                if event["event"] == "retry_wait" {
                    notices.push(event["task_id"].clone());
                }
            },
        );
        assert_eq!(
            stopped,
            Err(AppError::TickBudgetExceeded {
                limit: opts.max_ticks,
                resumability: BudgetStopResumability::Resumable,
            })
        );
        assert_eq!(notices, ["T-A"]);
        assert_eq!(starts, [("T-A", 0), ("T-B", 0)]);
        assert_eq!(clock.now().as_millis(), u64::from(poll));
        Ok(())
    }

    #[cfg(feature = "sim")]
    pub(crate) fn check_in_doubt(dir: &Path, code: u8, exhaust: bool) -> io::Result<()> {
        use symbiote_sim::{run_until_simulated_crash, simulate_crash};

        let mut opts = fixture(dir, PARALLEL)?;
        opts.max_blocked_polls = MaxBlockedPolls::const_new::<1>();
        let clock = ManualClock::new();
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(agy_ok("lost"));
        let crashed = run_until_simulated_crash(|| {
            execute_plan_with_spawner_and_clock(
                &opts,
                SyncRunnerSpawner(&mut runner),
                &clock,
                |_| {},
                |line| {
                    let event: Value = serde_json::from_str(line).expect("progress");
                    if event["event"] == "job_submitted" && event["job_id"] == 2 {
                        simulate_crash();
                    }
                },
            )
        });
        assert!(crashed.is_err());
        assert_eq!(runner.recorded().len(), 1);
        opts.resume = ResumeMode::Resume;
        runner.push_output(ProcessOutput::new(ProcessExit::Exited(ExitCode::new(code)), "", ""));
        if exhaust {
            runner.push_stdout("");
            runner.push_stdout("");
        } else {
            runner.push_stdout(agy_ok("finished"));
        }
        let mut events = Vec::new();
        let state = opts.state_dir.as_ref().expect("durable session");
        let stopped = execute_plan_with_spawner_and_clock(
            &opts,
            SyncRunnerSpawner(&mut runner),
            &clock,
            |duration| {
                let _ = clock.advance(duration);
                assert!(clock.now().as_millis() <= 150_000);
            },
            |line| {
                let event: Value = serde_json::from_str(line).expect("progress");
                if event["event"] == "retry_wait" {
                    let status = crate::inspect_session_status(state).expect("waiting session");
                    assert_eq!(status.disposition, crate::StatusDisposition::Active);
                }
                if event["event"] == "halted" {
                    let status = crate::inspect_session_status(state).expect("halted session");
                    let expected = if exhaust {
                        crate::StatusDisposition::Active
                    } else {
                        crate::StatusDisposition::InDoubt
                    };
                    assert_eq!(status.disposition, expected);
                }
                if event["event"] == "retry_limit_reached" {
                    assert_eq!(event["task_id"], "T-B");
                    assert_eq!(event["job_id"], 5);
                }
                if let Some(
                    name @ ("retry_wait"
                    | "job_retried"
                    | "job_succeeded"
                    | "job_failed"
                    | "retry_limit_reached"
                    | "halted"),
                ) = event["event"].as_str()
                {
                    events.push((name.to_owned(), clock.now().as_millis()));
                }
            },
        );
        assert!(
            matches!(&stopped, Err(AppError::JobsInDoubt(jobs))
            if jobs.len() == 1 && jobs[0].job_id.as_u64() == 2),
            "{stopped:?}"
        );
        assert_eq!(runner.recorded().len(), if exhaust { 4 } else { 3 });
        let status = crate::inspect_session_status(state).expect("stranded session");
        assert_eq!(status.disposition, crate::StatusDisposition::InDoubt);
        let mut expected = vec![("job_failed", 0), ("retry_wait", 0), ("job_retried", 30_000)];
        if exhaust {
            expected.extend([
                ("job_failed", 30_000),
                ("retry_wait", 30_000),
                ("job_retried", 150_000),
                ("job_failed", 150_000),
                ("retry_limit_reached", 150_000),
                ("halted", 150_000),
            ]);
        } else {
            expected.extend([("job_succeeded", 30_000), ("halted", 30_000)]);
        }
        assert!(events.iter().map(|(name, at)| (name.as_str(), *at)).eq(expected), "{events:?}");
        Ok(())
    }

    #[cfg(feature = "sim")]
    #[test]
    fn uses_the_free_slot_for_a_retry_before_reporting_the_unowned_job() -> io::Result<()> {
        check_in_doubt(&TempPlanDir::new("retry-in-doubt")?.path, 1, false)
    }

    #[cfg(feature = "sim")]
    #[test]
    fn reports_the_limit_before_halting_for_an_unowned_job() -> io::Result<()> {
        check_in_doubt(&TempPlanDir::new("limit-in-doubt")?.path, 1, true)
    }

    pub(crate) fn check_trial_and_limit(dir: &Path, code: u8) -> io::Result<()> {
        fs::create_dir(dir.join("work"))?;
        let plan = dir.join("work/tasks.yaml");
        fs::write(&plan, PARALLEL)?;
        let gates = dir.join("checks.json");
        fs::write(
            &gates,
            json!({"format_version": 1, "gates": [
                {"program": "check", "fails_before_work": true}
            ]})
            .to_string(),
        )?;
        let opts = super::execute_plan_with_ports::options(&[
            "run-plan",
            &plan.to_string_lossy(),
            "--state-dir",
            &dir.join("state").to_string_lossy(),
            "--capacity",
            "2",
            "--gate-spec",
            &gates.to_string_lossy(),
            "--max-task-tries",
            "1",
        ])?;
        let state = opts.state_dir.as_ref().expect("durable session");
        let mut runner = FakeProcessRunner::new();
        // T-A's trial passes without work. T-B's trial fails, then its worker fails three times.
        runner.push_stdout("");
        for _ in 0..4 {
            runner.push_output(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::new(code)),
                "",
                "",
            ));
        }
        let clock = ManualClock::new();
        let mut waits = Vec::new();
        let mut limits = Vec::new();
        let result = execute_plan_with_spawner_and_clock(
            &opts,
            SyncRunnerSpawner(&mut runner),
            &clock,
            |duration| {
                let _ = clock.advance(duration);
                assert!(clock.now().as_millis() <= 150_000);
            },
            |line| {
                let value: Value = serde_json::from_str(line).expect("progress");
                if value["event"] == "retry_wait" {
                    waits.push(crate::inspect_session_status(state).expect("waiting").disposition);
                }
                if value["event"] == "retry_limit_reached" {
                    limits.push(value["task_id"].clone());
                }
            },
        );

        assert_eq!(
            result,
            Err(AppError::InvalidConfig {
                field: "gate_spec",
                detail: "Gate `check` for task `T-A` passes without any work.".to_owned(),
            })
        );
        assert_eq!(runner.recorded().len(), 5);
        assert_eq!(clock.now().as_millis(), 150_000);
        assert_eq!(waits, [crate::StatusDisposition::Active; 2]);
        assert_eq!(limits, ["T-B"]);
        assert_eq!(
            crate::inspect_session_status(state).expect("halted").disposition,
            crate::StatusDisposition::Stuck
        );
        Ok(())
    }

    #[test]
    fn stays_active_during_retries_and_reports_the_gate_trial_at_halt() -> io::Result<()> {
        check_trial_and_limit(&TempPlanDir::new("retry-trial")?.path, 1)
    }

    pub(crate) fn check_frozen_clock(dir: &Path, start: u64) -> io::Result<()> {
        let mut opts = fixture(dir, SINGLE)?;
        opts.state_dir = None;
        let clock = ManualClock::frozen(MonotonicInstant::from_millis(start));
        // A signal during the last wait is an interruption, not a broken clock.
        for signal in [false, true] {
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout("");
            runner.push_stdout(agy_ok("too soon"));
            let interrupt = AtomicBool::new(false);
            let mut waits = 0;
            let stopped = symbiote::execute_plan_with_spawner_clock_and_interrupt(
                &opts,
                SyncRunnerSpawner(&mut runner),
                &clock,
                &interrupt,
                |_| {
                    waits += 1;
                    assert!(waits <= 600);
                    interrupt.store(signal && waits == 600, Ordering::Release);
                },
                |_| {},
            );
            if signal {
                assert!(matches!(stopped, Err(AppError::Interrupted { .. })), "{stopped:?}");
            } else {
                assert!(matches!(stopped, Err(AppError::InvalidConfig { field: "clock", .. })));
            }
            assert_eq!(waits, 600);
            assert_eq!(runner.recorded().len(), 1);
        }

        let mut opts = fixture(dir, PARALLEL)?;
        opts.state_dir = None;
        opts.poll_ms = PollIntervalMs::const_new::<51>();
        let clock = ManualClock::frozen(MonotonicInstant::ZERO);
        let mut starts = Vec::new();
        let mut polls = Vec::new();
        let stopped = execute_plan_with_spawner_and_clock(
            &opts,
            Siblings { clock: &clock, starts: &mut starts },
            &clock,
            |duration| {
                polls.push(duration.as_millis());
                assert!(polls.len() <= 2);
            },
            |_| {},
        );
        assert!(matches!(stopped, Err(AppError::InvalidConfig { field: "clock", .. })));
        assert_eq!(starts, [("T-A", 0), ("T-B", 0)]);
        assert_eq!(polls, [50, 50]);
        Ok(())
    }

    pub(crate) fn check_short_waits(dir: &Path, step_ms: u64) -> io::Result<()> {
        let mut opts = fixture(dir, SINGLE)?;
        opts.state_dir = None;
        let clock = ManualClock::new();
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout("");
        runner.push_stdout(agy_ok("done"));
        let result = execute_plan_with_spawner_and_clock(
            &opts,
            SyncRunnerSpawner(&mut runner),
            &clock,
            |duration| {
                assert!(!duration.is_zero());
                let _ = clock.advance_millis(step_ms);
            },
            |_| {},
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(clock.now().as_millis(), 30_000_u64.div_ceil(step_ms) * step_ms);
        assert_eq!(runner.recorded().len(), 2);
        Ok(())
    }

    #[test]
    fn bounds_waits_when_the_retry_clock_stops() -> io::Result<()> {
        check_frozen_clock(&TempPlanDir::new("retry-stalled")?.path, 0)
    }

    #[test]
    fn rechecks_the_deadline_after_early_and_late_wakes() -> io::Result<()> {
        let dir = TempPlanDir::new("retry-wake")?;
        check_short_waits(&dir.path, 49)?;
        check_short_waits(&dir.path, 51)
    }

    pub(crate) fn check_classes() {
        use super::super::retry::transient;
        use symbiote_kernel::FailureKind;
        for class in [
            CliFailureClass::ProcessExit,
            CliFailureClass::ProviderError,
            CliFailureClass::EmptyOutput,
            CliFailureClass::MalformedOutput,
            CliFailureClass::MissingAssistantText,
            CliFailureClass::TimedOut,
            CliFailureClass::LivenessTimedOut,
        ] {
            for reason in [
                FailureKind::CapabilityError,
                FailureKind::ValidationRejected,
                FailureKind::TimedOut,
                FailureKind::Cancelled,
            ] {
                assert_eq!(transient(class, reason), class.failure_kind() == reason, "{class}");
            }
        }
        for class in [
            CliFailureClass::UnroutedJob,
            CliFailureClass::PromptTooLarge,
            CliFailureClass::SpawnFailed,
            CliFailureClass::PollFailed,
            CliFailureClass::ValidationRejected,
            CliFailureClass::Cancelled,
        ] {
            assert!(!transient(class, class.failure_kind()), "{class}");
        }
    }

    pub(crate) fn check_backoff(dir: &Path, poll: u16) -> io::Result<()> {
        let mut opts = fixture(dir, SINGLE)?;
        opts.state_dir = None;
        opts.poll_ms = poll.to_string().parse().expect("poll");
        opts.max_blocked_polls = MaxBlockedPolls::const_new::<1>();
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(r#"{"status":"ERROR","error":"private detail"}"#);
        runner.push_stdout("{");
        runner.push_stdout(r#"{"status":"SUCCESS"}"#);
        runner.push_stdout(agy_ok("unexpected fourth start"));
        let clock = Arc::new(ManualClock::at_epoch(
            MonotonicInstant::ZERO,
            EpochMillis::from_millis(1_700_000_000_000),
        ));
        let checked = SteppingTestClock::new(Arc::clone(&clock), 0);
        let mut notices = Vec::new();
        let mut failures = Vec::new();
        let result = execute_plan_with_spawner_and_clock(
            &opts,
            SyncRunnerSpawner(&mut runner),
            &checked,
            |duration| {
                assert!(!duration.is_zero() && duration.as_millis() <= 50);
                let _ = clock.advance(duration);
                assert!(clock.now().as_millis() <= 150_000);
            },
            |line| {
                let value: Value = serde_json::from_str(line).expect("progress");
                match value["event"].as_str() {
                    Some("retry_wait" | "job_retried" | "retry_limit_reached") => {
                        notices.push(value);
                    }
                    Some("job_failed") => {
                        failures.push(clock.now().as_millis());
                        // A slow progress sink consumes part of the wait.
                        let _ = clock.advance_millis(20_000);
                    }
                    _ => {}
                }
            },
        );
        assert_eq!(result, Err(AppError::InvalidConfig {
            field: "run-plan",
            detail: "Task `T-A` reached the retry limit of 3 attempts. Last failure: validation_rejected.".to_owned(),
        }));
        assert_eq!(runner.recorded().len(), 3);
        assert_eq!(failures, [0, 30_000, 150_000]);
        // The first replacement has task fields that synthetic retries do not have.
        let golden: Vec<_> =
            include_str!("../fixtures/run_plan_ndjson_v1.jsonl").lines().skip(27).collect();
        assert_eq!(notices.len(), 5);
        assert_eq!(
            [notices[0].to_string(), notices[1].to_string(), notices[4].to_string()],
            golden.as_slice()
        );
        assert_eq!(notices[2]["failure_class"], "malformed_output");
        assert_eq!(notices[2]["delay_ms"], 120_000);
        assert_eq!(notices[2]["retry_at_epoch_ms"], 1_700_000_150_000_u64);
        assert_eq!(notices[3]["task_id"], "T-A");
        assert_eq!(notices[3]["superseded_job_id"], 2);
        assert_eq!(notices[3]["replacement_job_id"], 3);
        assert_eq!(notices[3]["reason"], "validation_rejected");
        assert_eq!(notices[3]["diagnostic"], "job rejected by validation rules");
        assert_eq!(notices[3]["attempt"], 3);
        assert_eq!(notices[3]["max_tries"], 3);
        Ok(())
    }

    #[cfg(feature = "sim")]
    pub(crate) fn check_stopped_wait(dir: &Path, stop_ms: u64, crash: bool) -> io::Result<()> {
        use symbiote_sim::{run_until_simulated_crash, simulate_crash};

        let mut opts = fixture(dir, SINGLE)?;
        opts.poll_ms = PollIntervalMs::const_new::<60_000>();
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout("");
        runner.push_stdout("");
        runner.push_stdout(agy_ok("finished"));
        let clock = ManualClock::new();
        let interrupt = AtomicBool::new(false);
        let mut retries = Vec::new();
        let state = opts.state_dir.as_ref().expect("durable session");
        let stopped = run_until_simulated_crash(|| {
            symbiote::execute_plan_with_spawner_clock_and_interrupt(
                &opts,
                SyncRunnerSpawner(&mut runner),
                &clock,
                &interrupt,
                |duration| {
                    assert!(!interrupt.load(Ordering::Acquire), "another wait after SIGINT");
                    let _ = clock.advance(duration);
                    if clock.now().as_millis() >= stop_ms {
                        if crash {
                            simulate_crash();
                        }
                        interrupt.store(true, Ordering::Release);
                    }
                },
                |line| {
                    let value: Value = serde_json::from_str(line).expect("progress");
                    if value["event"] == "retry_wait" {
                        let status = crate::inspect_session_status(state).expect("live session");
                        assert_eq!(status.disposition, crate::StatusDisposition::Active);
                    }
                    if value["event"] == "job_retried" {
                        retries.push(value);
                    }
                },
            )
        });
        if crash {
            assert!(stopped.is_err());
        } else {
            assert!(matches!(
                stopped,
                Ok(Err(AppError::Interrupted {
                    resumability: crate::InterruptResumability::Clean(
                        BudgetStopResumability::Resumable
                    )
                }))
            ));
        }
        assert!(clock.now().as_millis() < stop_ms + 50);
        let status = crate::inspect_session_status(state).expect("stopped session");
        assert_eq!(status.disposition, crate::StatusDisposition::Idle);
        let attempts = if stop_ms > 30_000 { 2 } else { 1 };
        assert_eq!(runner.recorded().len(), attempts);
        assert_eq!(retries.len(), attempts - 1);
        opts.resume = ResumeMode::Resume;
        let resumed = run(&opts, &mut runner, &mut retries);
        let Ok(PlanExecutionOutput::Executed(summary)) = resumed else {
            return Err(io::Error::other(format!("resume: {resumed:?}")));
        };
        assert_eq!(&summary.final_context.items()[1..], ["finished"]);
        assert_eq!(runner.recorded().len(), 3);
        assert_eq!(retries.len(), 2);
        assert_eq!(retries[0]["attempt"], 2);
        assert_eq!(retries[1]["attempt"], 3);
        assert_eq!(retries[1]["superseded_job_id"], retries[0]["replacement_job_id"]);
        let signals = fs::read_to_string(
            dir.join("state").join(symbiote_runtime::BABL_SIGNAL_LOG_FILE_NAME),
        )?;
        for (old, new) in [(1, 2), (2, 3)] {
            let summary =
                format!("retry/in-doubt episode: job {old} retried as replacement job {new}");
            assert_eq!(signals.matches(&summary).count(), 1, "{signals}");
        }
        Ok(())
    }

    #[test]
    fn resumes_the_queued_task_and_retries_the_interrupted_task() -> io::Result<()> {
        check_resume_after_signal(&TempPlanDir::new("signal-resume")?.path, 1)
    }

    #[test]
    fn retries_only_transient_failures_at_the_announced_times() -> io::Result<()> {
        check_classes();
        check_backoff(&TempPlanDir::new("backoff")?.path, 60_000)
    }

    #[cfg(feature = "sim")]
    #[test]
    fn resumes_after_a_signal_or_crash_during_a_pause_without_spending_a_try() -> io::Result<()> {
        check_stopped_wait(&TempPlanDir::new("signal")?.path, 101, false)?;
        check_stopped_wait(&TempPlanDir::new("crash")?.path, 37_500, true)
    }

    pub(crate) fn check_interrupted_provenance(dir: &Path, oid: &str) -> io::Result<()> {
        let git = dir.join("repo/.git");
        fs::create_dir_all(&git)?;
        fs::write(git.join("HEAD"), format!("{oid}\n"))?;
        let opts = fixture(dir, &format!("{SINGLE}  git_worktree_path: repo\n"))?;
        let log = dir.join("state").join(crate::provenance::PROVENANCE_LOG_FILE_NAME);
        let flag = AtomicBool::new(false);
        // The spawn failure is already queued when the signal arrives.
        let mut runner = FakeProcessRunner::new();
        runner.push_error(ProcessError::IoFailed("spawn failed".to_owned()));
        let result = symbiote::execute_plan_with_spawner_clock_and_interrupt(
            &opts,
            SyncRunnerSpawner(&mut runner),
            ManualClock::new(),
            &flag,
            |_| {},
            |line| {
                if line.contains("\"event\":\"job_submitted\"") {
                    fs::remove_file(&log).expect("started worktree span");
                    fs::create_dir(&log).expect("block provenance append");
                    flag.store(true, Ordering::Release);
                }
            },
        );
        assert!(
            matches!(result, Err(AppError::Io { operation: "open provenance log for append", .. })),
            "{result:?}"
        );
        Ok(())
    }

    #[test]
    fn reports_a_provenance_error_while_draining_a_finished_job() -> io::Result<()> {
        check_interrupted_provenance(&TempPlanDir::new("signal-span")?.path, &"1".repeat(40))
    }

    pub(crate) fn check_unsynced_interruption(dir: &Path, at: &str) -> io::Result<()> {
        let opts = fixture(dir, SINGLE)?;
        let interrupt = AtomicBool::new(false);
        let in_doubt = std::rc::Rc::new(core::cell::Cell::new(false));
        let fail_evidence = std::rc::Rc::clone(&in_doubt);
        let sync = std::rc::Rc::new(move |file: &fs::File| {
            if fail_evidence.get() {
                return Err(io::Error::other("cannot sync evidence"));
            }
            file.sync_data()
        });
        let result = symbiote_runtime::sync_probe::with_sync(sync, || {
            symbiote::execute_plan_with_spawner_clock_and_interrupt(
                &opts,
                HangingSpawner,
                ManualClock::new(),
                &interrupt,
                |_| {},
                |line| {
                    let value: Value = serde_json::from_str(line).expect("progress");
                    if value["event"] == at {
                        interrupt.store(true, Ordering::Release);
                    }
                    if value["event"] == "job_in_doubt" {
                        in_doubt.set(true);
                    }
                    assert_ne!(value["event"], "retry_evidence_recorded");
                },
            )
        });
        assert!(in_doubt.get());
        assert!(matches!(result, Err(AppError::Runtime(_))), "{result:?}");
        Ok(())
    }

    #[test]
    fn reports_a_drain_error_when_retry_evidence_cannot_be_saved() -> io::Result<()> {
        check_unsynced_interruption(&TempPlanDir::new("signal-sync")?.path, "job_running")
    }

    pub(crate) fn check_unsynced_retry(dir: &Path, delta: &str, on_resume: bool) -> io::Result<()> {
        let mut opts = fixture(dir, SINGLE)?;
        let mut runner = FakeProcessRunner::new();
        if on_resume {
            runner.push_stdout("refused");
            assert_eq!(
                run(&opts, &mut runner, &mut Vec::new()),
                Err(AppError::SessionHalted(HaltKind::Idle))
            );
            opts.resume = ResumeMode::Resume;
        } else {
            runner.push_stdout("");
        }
        runner.push_stdout(agy_ok(delta));
        let clock = Arc::new(ManualClock::new());
        let observed = Arc::clone(&clock);
        let recovered = std::rc::Rc::new(core::cell::Cell::new(false));
        let after_recovery = std::rc::Rc::clone(&recovered);
        let fail_retry = std::rc::Rc::new(move |file: &fs::File| {
            if after_recovery.get() || observed.now().as_millis() == 30_000 {
                return Err(io::Error::other("cannot sync replacement"));
            }
            file.sync_data()
        });
        let result = symbiote_runtime::sync_probe::with_sync(fail_retry, || {
            execute_plan_with_spawner_and_clock(
                &opts,
                SyncRunnerSpawner(&mut runner),
                &clock,
                |duration| {
                    let _ = clock.advance(duration);
                },
                |line| {
                    if line.contains("\"event\":\"session_recovered\"") {
                        recovered.set(true);
                    }
                    assert!(!line.contains("\"event\":\"job_retried\""));
                },
            )
        });
        assert!(matches!(result, Err(AppError::Runtime(_))), "{result:?}");
        assert_eq!(recovered.get(), on_resume);
        assert_eq!(clock.now().as_millis(), if on_resume { 0 } else { 30_000 });
        assert_eq!(runner.recorded().len(), 1);

        opts.resume = ResumeMode::Resume;
        let result = run(&opts, &mut runner, &mut Vec::new());
        let Ok(PlanExecutionOutput::Executed(summary)) = result else {
            return Err(io::Error::other(format!("resume: {result:?}")));
        };
        assert_eq!(runner.recorded().len(), 2);
        assert_eq!(&summary.final_context.items()[1..], [delta]);
        Ok(())
    }

    #[test]
    fn leaves_the_replacement_for_resume_when_logging_it_fails() -> io::Result<()> {
        check_unsynced_retry(&TempPlanDir::new("retry-sync")?.path, "done", false)?;
        check_unsynced_retry(&TempPlanDir::new("resume-sync")?.path, "done", true)
    }

    /// The second worker runs until the first task's retry is due.
    struct Siblings<'a> {
        clock: &'a ManualClock,
        starts: &'a mut Vec<(&'static str, u64)>,
    }

    struct Answer<'a> {
        clock: &'a ManualClock,
        ready: u64,
        text: String,
    }

    impl SpawnedProcess for Answer<'_> {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok((self.clock.now().as_millis() >= self.ready).then(|| {
                ProcessOutput::new(ProcessExit::SUCCESS, std::mem::take(&mut self.text), "")
            }))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    impl<'a> ProcessSpawner for Siblings<'a> {
        type Handle = Answer<'a>;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            let prompt = spec.args.as_slice().join(" ");
            let task = ["T-A", "T-B"].into_iter().find(|task| prompt.contains(task)).expect("task");
            self.starts.push((task, self.clock.now().as_millis()));
            let (ready, text) = match self.starts.len() {
                1 => (0, String::new()),
                2 => (30_000, agy_ok("sibling")),
                _ => (0, agy_ok("replacement")),
            };
            Ok(Answer { clock: self.clock, ready, text })
        }
    }

    pub(crate) fn check_siblings(dir: &Path, poll: u16) -> io::Result<()> {
        let mut opts = fixture(dir, PARALLEL)?;
        opts.state_dir = None;
        opts.poll_ms = poll.to_string().parse().expect("poll");
        for stop in [false, true] {
            let clock = ManualClock::new();
            let mut starts = Vec::new();
            let interrupt = AtomicBool::new(false);
            let mut cancelled = None;
            let result = symbiote::execute_plan_with_spawner_clock_and_interrupt(
                &opts,
                Siblings { clock: &clock, starts: &mut starts },
                &clock,
                &interrupt,
                |duration| {
                    let _ = clock.advance(duration);
                    assert!(clock.now().as_millis() <= 30_000);
                    interrupt.store(stop, Ordering::Release);
                },
                |line| {
                    let value: Value = serde_json::from_str(line).expect("progress");
                    if value["event"] == "interrupted" {
                        cancelled = Some(value["cancelled_job_ids"].clone());
                    }
                },
            );
            if stop {
                assert_eq!(
                    result,
                    Err(AppError::Interrupted {
                        resumability: crate::InterruptResumability::Clean(
                            BudgetStopResumability::Transient
                        )
                    })
                );
                assert_eq!(starts, [("T-A", 0), ("T-B", 0)]);
                // The split is job 1, followed by T-A and T-B.
                assert_eq!(cancelled, Some(serde_json::json!([3])));
            } else {
                let Ok(PlanExecutionOutput::Executed(summary)) = result else {
                    return Err(io::Error::other(format!("siblings: {result:?}")));
                };
                assert_eq!(starts, [("T-A", 0), ("T-B", 0), ("T-A", 30_000)]);
                assert_eq!(summary.ticks.into_inner() + 1, summary.accepted_events.into_inner());
                assert_eq!(cancelled, None);
            }
        }
        Ok(())
    }

    #[test]
    fn runs_a_ready_sibling_and_wakes_before_a_long_poll_ends() -> io::Result<()> {
        check_siblings(&TempPlanDir::new("retry-poll")?.path, 60_000)
    }

    #[cfg(feature = "sim")]
    pub(crate) fn check_fork_resume(dir: &Path, code: u8) -> io::Result<()> {
        use symbiote_sim::{run_until_simulated_crash, simulate_crash};

        let mut opts = fixture(dir, PARALLEL)?;
        let mut runner = FakeProcessRunner::new();
        let stopped = run_until_simulated_crash(|| {
            execute_plan_with_spawner(
                &opts,
                SyncRunnerSpawner(&mut runner),
                |_| {},
                |line| {
                    if line.contains("\"event\":\"job_submitted\"") {
                        simulate_crash();
                    }
                },
            )
        });
        assert!(stopped.is_err());
        assert_eq!(runner.recorded().len(), 0);

        opts.resume = ResumeMode::Resume;
        runner.push_output(ProcessOutput::new(ProcessExit::Exited(ExitCode::new(code)), "", ""));
        runner.push_stdout(agy_ok("second"));
        runner.push_stdout(agy_ok("first"));
        let mut retries = Vec::new();
        let result = run(&opts, &mut runner, &mut retries);
        let Ok(PlanExecutionOutput::Executed(summary)) = result else {
            return Err(io::Error::other(format!("fork resume: {result:?}")));
        };
        // Session start and creation and submission of the fork preceded this run.
        assert_eq!(summary.ticks.into_inner() + 3, summary.accepted_events.into_inner());
        assert_eq!(runner.recorded().len(), 3);
        assert_eq!(retries.len(), 2);
        assert_eq!(retries[0]["superseded_job_id"], 1);
        assert_eq!(retries[1]["task_id"], "T-A");
        assert_eq!(retries[1]["attempt"], 2);
        Ok(())
    }

    #[cfg(feature = "sim")]
    #[test]
    fn recovers_a_fork_before_retrying_a_failed_task() -> io::Result<()> {
        check_fork_resume(&TempPlanDir::new("retry-fork")?.path, 1)
    }

    pub(crate) fn check_parallel(dir: &Path, code: u8) -> io::Result<()> {
        fs::create_dir(dir.join("second"))?;
        fs::create_dir(dir.join("third"))?;
        let mut opts = fixture(
            dir,
            "tasks:
- id: T-A
  title: First
  status: pending
- id: T-B
  title: Second
  status: pending
  depends_on: [T-A]
  git_worktree_path: second
- id: T-C
  title: Third
  status: pending
  depends_on: [T-A]
  git_worktree_path: third
",
        )?;
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(agy_ok("earlier-result"));
        runner.push_output(ProcessOutput::new(ProcessExit::Exited(ExitCode::new(code)), "", ""));
        runner.push_error(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<1>() });
        let mut retries = Vec::new();
        runner.push_stdout(agy_ok("second-result"));
        runner.push_stdout(agy_ok("third-result"));
        let result = run(&opts, &mut runner, &mut retries);

        let Ok(PlanExecutionOutput::Executed(summary)) = result else {
            return Err(io::Error::other(format!("resume: {result:?}")));
        };
        // Process results are queued in dispatch order. The join uses plan order.
        let mut expected_context = vec!["earlier-result"];
        assert_ne!(runner.recorded()[1].working_dir, runner.recorded()[2].working_dir);
        assert_eq!(runner.recorded().len(), 5);
        assert_eq!(retries.len(), 2);
        for (i, task, reason) in [(0, "T-B", "capability_error"), (1, "T-C", "timed_out")] {
            assert_eq!(retries[i]["task_id"], task);
            assert_eq!(retries[i]["reason"], reason);
            assert_eq!(retries[i]["attempt"], 2);
            assert_eq!(retries[i]["max_tries"], 3);
            let (index, spec) = runner.recorded()[3..]
                .iter()
                .enumerate()
                .find(|(_, spec)| spec.args.as_slice().join(" ").contains(task))
                .expect("replacement for this task");
            expected_context.push(["second-result", "third-result"][index]);
            assert_eq!(spec.working_dir, runner.recorded()[1 + i].working_dir);
            let prompt = format!("{} {}", spec.args.as_slice().join(" "), spec.stdin.as_str());
            for expected in [
                task,
                reason,
                "earlier-result",
                "earlier attempt failed",
                "unfinished work",
                "continue",
                "Do not start over",
            ] {
                assert!(prompt.contains(expected), "missing {expected} in {prompt}");
            }
        }
        assert_eq!(&summary.final_context.items()[1..], expected_context);
        opts.resume = ResumeMode::Resume;
        assert!(run(&opts, &mut runner, &mut retries).is_ok());
        assert_eq!(runner.recorded().len(), 5);
        assert_eq!(retries.len(), 2);
        Ok(())
    }

    pub(crate) fn check_limit(dir: &Path, invalid: &str) -> io::Result<()> {
        let mut opts = fixture(dir, SINGLE)?;
        let mut runner = FakeProcessRunner::new();
        let mut retries = Vec::new();
        for turn in 1..=4 {
            runner.push_stdout(invalid);
            let result = run(&opts, &mut runner, &mut retries);
            let expected = if turn < 3 {
                AppError::SessionHalted(HaltKind::Idle)
            } else {
                AppError::InvalidConfig {
                    field: "run-plan",
                    detail: "Task `T-A` reached the retry limit of 3 attempts. Last failure: validation_rejected.".to_owned(),
                }
            };
            assert_eq!(result, Err(expected));
            assert_eq!(runner.recorded().len(), turn.min(3));
            assert_eq!(retries.len(), if turn < 3 { turn - 1 } else { 3 });
            opts.resume = ResumeMode::Resume;
        }
        assert_eq!(retries[1]["superseded_job_id"], retries[0]["replacement_job_id"]);
        assert_eq!(retries[1]["attempt"], 3);
        assert_eq!(retries[2]["event"], "retry_limit_reached");
        assert_eq!(retries[2]["job_id"], retries[1]["replacement_job_id"]);
        assert_eq!(retries[2]["task_id"], "T-A");
        assert_eq!(retries[2]["attempts"], 3);
        assert_eq!(retries[2]["max_tries"], 3);
        Ok(())
    }

    pub(crate) fn check_not_done(dir: &Path, delta: &str) -> io::Result<()> {
        let mut opts = fixture(dir, SINGLE)?;
        let mut runner = FakeProcessRunner::new();
        runner.push_stdout("");
        runner.push_stdout("");
        runner.push_stdout(
            json!({
                "status": "SUCCESS", "structured_output": {"outcome": 2, "context_delta": [delta]}
            })
            .to_string(),
        );
        runner.push_stdout(agy_ok("unexpected"));
        let mut retries = Vec::new();
        for mode in [ResumeMode::Fresh, ResumeMode::Resume, ResumeMode::Resume, ResumeMode::Resume]
        {
            opts.resume = mode;
            assert_eq!(
                run(&opts, &mut runner, &mut retries),
                Err(AppError::SessionHalted(HaltKind::Idle))
            );
        }
        assert_eq!(retries.len(), 2);
        assert_eq!(runner.recorded().len(), 3);
        Ok(())
    }

    #[cfg(feature = "sim")]
    pub(crate) fn check_queued_retry(dir: &Path, delta: &str) -> io::Result<()> {
        use symbiote_adapter_cli::worker_log::MAX_WORKER_LOG_BYTES;
        use symbiote_sim::{run_until_simulated_crash, simulate_crash};

        let mut opts = fixture(dir, SINGLE)?;
        opts.provider = CliProviderChoice::Codex;
        opts.worker_mode = CliExecutionMode::WorkspaceWrite;
        let mut runner = FakeProcessRunner::new();
        runner.push_error(ProcessError::IoFailed(format!(
            "Codex worker log exceeded {MAX_WORKER_LOG_BYTES} byte limit (stdout and stderr)"
        )));
        let mut retries = Vec::new();
        assert_eq!(
            run(&opts, &mut runner, &mut retries),
            Err(AppError::SessionHalted(HaltKind::Idle))
        );
        opts.resume = ResumeMode::Resume;
        let stopped = run_until_simulated_crash(|| {
            execute_plan_with_spawner(
                &opts,
                SyncRunnerSpawner(&mut runner),
                |_| {},
                |line| {
                    let value: Value = serde_json::from_str(line).expect("progress");
                    if value["event"] == "job_retried" {
                        retries.push(value);
                        simulate_crash();
                    }
                },
            )
        });
        assert!(stopped.is_err());
        assert_eq!(runner.recorded().len(), 1);
        runner.push_stdout(
            json!({
                "type": "item.completed",
                "item": {
                    "type": "agent_message",
                    "text": json!({"outcome": 1, "context_delta": [delta]}).to_string()
                }
            })
            .to_string(),
        );

        let result = run(&opts, &mut runner, &mut retries);

        let Ok(PlanExecutionOutput::Executed(summary)) = result else {
            return Err(io::Error::other(format!("resume: {result:?}")));
        };
        assert_eq!(&summary.final_context.items()[1..], [delta]);
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0]["task_id"], "T-A");
        assert_eq!(retries[0]["reason"], "capability_error");
        assert_eq!(runner.recorded().len(), 2);
        let retry = &runner.recorded()[1];
        assert_eq!(retry.working_dir, runner.recorded()[0].working_dir);
        let prompt = retry.stdin.as_str();
        for phrase in ["capability_error", "unfinished work", "continue", "Do not start over"] {
            assert!(prompt.contains(phrase), "missing {phrase} in {prompt}");
        }
        Ok(())
    }

    #[cfg(feature = "sim")]
    #[test]
    fn restores_the_prompt_after_a_crash_between_retry_and_dispatch() -> io::Result<()> {
        check_queued_retry(&TempPlanDir::new("queued-retry")?.path, "continued")
    }

    /// Bound to `spec/features/app.feature` (`@APP-51`).
    #[test]
    fn retries_failed_siblings_with_their_own_prompts_and_inputs() -> io::Result<()> {
        check_parallel(&TempPlanDir::new("parallel-retry")?.path, 1)
    }

    #[test]
    fn stops_after_three_failed_tries_across_resumes() -> io::Result<()> {
        check_limit(&TempPlanDir::new("retry-limit")?.path, "refused")
    }

    #[test]
    fn leaves_an_explicit_not_done_final_on_resume() -> io::Result<()> {
        check_not_done(&TempPlanDir::new("not-done")?.path, "unfinished")
    }
}

pub(super) mod gate_trials {
    use super::*;
    use symbiote::{CliExitCode, SyncRunnerSpawner, format_plan_dry_run};
    use symbiote_adapter_cli::{CliTimeoutSecs, ExitCode};
    use symbiote_plan::{MaxTaskTries, PlanFilter};

    fn fixture(dir: &Path, seconds: u16) -> io::Result<RunPlanOptions> {
        let workspace = dir.join("work");
        fs::create_dir_all(workspace.join("task"))?;
        let plan = workspace.join("tasks.yaml");
        fs::write(
            &plan,
            "tasks:\n- id: T-A\n  title: Fix\n  status: pending\n  git_worktree_path: task\n",
        )?;
        let spec = dir.join("checks.json");
        fs::write(&spec, json!({"format_version": 1, "gates": [
            {"program":"lint"},
            {"program":"check","args":["regression"],"fails_before_work":true,"timeout_secs":seconds},
            {"program":"suite","fails_before_work":false}
        ]}).to_string())?;
        super::execute_plan_with_ports::options(&[
            "run-plan",
            &plan.to_string_lossy(),
            "--gate-spec",
            &spec.to_string_lossy(),
            "--max-task-tries",
            "1",
        ])
    }

    pub(crate) fn check_limits(dir: &Path, tasks: usize) -> io::Result<()> {
        use core::fmt::Write as _;
        use symbiote_plan::CompileError;

        let mut opts = fixture(dir, 1)?;
        opts.execution_mode = ExecutionMode::DryRun;
        opts.filter = PlanFilterMode::Runnable;
        let plan = dir.join("work/tasks.yaml");
        let mut runner = FakeProcessRunner::new();
        fs::write(&plan, "tasks:\n- id: DONE\n  title: Done\n  status: completed\n")?;
        let empty =
            execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});
        assert_eq!(
            empty,
            Err(AppError::PlanCompile(CompileError::EmptySubgraph {
                filter: PlanFilter::Runnable,
            }))
        );

        let mut yaml = String::from("tasks:\n");
        for index in 0..tasks {
            writeln!(yaml, "- id: T-{index}\n  title: Fix\n  status: pending")
                .expect("write to string");
        }
        fs::write(plan, yaml)?;
        let commands = vec![json!({"program":"check","fails_before_work":true}); 16];
        fs::write(
            dir.join("checks.json"),
            json!({"format_version":1,"gates":commands}).to_string(),
        )?;
        let oversized =
            execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});
        assert_eq!(
            oversized,
            Err(AppError::PlanCompile(CompileError::TransitionLimitExceeded {
                required: 2 + tasks * (16 + 3),
                max: symbiote_petri::MAX_TRANSITIONS,
            }))
        );
        assert_eq!(runner.recorded(), []);
        Ok(())
    }

    #[test]
    fn rejects_an_empty_selection_and_counts_trials_toward_the_transition_limit() -> io::Result<()>
    {
        check_limits(&TempPlanDir::new("trial-limits")?.path, 54)
    }

    pub(crate) fn check_refusals(dir: &Path, seconds: u16) -> io::Result<()> {
        let mut opts = fixture(dir, seconds)?;
        fs::write(
            dir.join("checks.json"),
            json!({"format_version": 1, "gates": [{
                "program": "check", "args": ["regression\ntest"],
                "fails_before_work": true, "timeout_secs": seconds
            }]})
            .to_string(),
        )?;
        let timeout =
            CliTimeoutSecs::try_new(core::num::NonZeroU16::new(seconds).expect("positive"))
                .expect("valid timeout");
        let pass = ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new());
        let signal = ProcessOutput::new(ProcessExit::Signaled, String::new(), String::new());
        for (response, reason) in [
            (Ok(pass), "passes without any work"),
            (Err(ProcessError::TimedOut { timeout }), "timed out before work started"),
            (
                Err(ProcessError::SpawnFailed {
                    program: "check".to_owned(),
                    detail: "missing".to_owned(),
                }),
                "could not start or finish before work",
            ),
            (Ok(signal), "ended without an exit code before work"),
        ] {
            opts.state_dir = Some(
                StateDirPath::try_new(dir.join(reason).to_string_lossy().into_owned())
                    .map_err(io::Error::other)?,
            );
            opts.resume = ResumeMode::Fresh;
            let mut runner = FakeProcessRunner::with_responses([response]);
            let result =
                execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});
            let error = result.expect_err("trial must block work");
            assert_eq!(error.cli_exit_code(), CliExitCode::Failure);
            assert_eq!(
                error,
                AppError::InvalidConfig {
                    field: "gate_spec",
                    detail: format!("Gate `check regression test` for task `T-A` {reason}."),
                }
            );
            opts.resume = ResumeMode::Resume;
            // A nonzero exit on retry permits work. A later provider failure
            // must not be attributed to the earlier timeout or launch failure.
            runner.push_output(ProcessOutput::new(ProcessExit::Exited(ExitCode::new(1)), "", ""));
            runner.push_stdout("refused");
            let resumed =
                execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});
            if reason == "passes without any work" {
                assert_eq!(resumed, Err(error));
                assert_eq!(runner.recorded().len(), 1);
            } else {
                assert_eq!(resumed, Err(AppError::SessionHalted(HaltKind::Idle)));
                assert_eq!(runner.recorded().len(), 3);
                assert_eq!(runner.recorded()[1].program.as_str(), "check");
                assert_eq!(runner.recorded()[2].program.as_str(), "agy");
                runner.push_stdout(agy_ok("fixed"));
                runner.push_stdout("");
                let finished = execute_plan_with_spawner(
                    &opts,
                    SyncRunnerSpawner(&mut runner),
                    |_| {},
                    |_| {},
                );
                assert!(finished.is_ok(), "{finished:?}");
                assert_eq!(runner.recorded().len(), 5);
            }
            assert_eq!(runner.recorded()[0].program.as_str(), "check");
            assert_eq!(runner.recorded()[0].args.as_slice(), ["regression\ntest"]);
        }
        Ok(())
    }

    pub(crate) fn check_first_attempt(dir: &Path, code: u8, message: &str) -> io::Result<()> {
        let opts = fixture(dir, 2)?;
        let mut runner = FakeProcessRunner::new();
        runner.push_output(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::new(code)),
            "baseline".to_owned(),
            message.to_owned(),
        ));
        runner.push_stdout(agy_ok("fixed"));
        for _ in 0..3 {
            runner.push_stdout("");
        }

        let result =
            execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});

        assert!(matches!(result, Ok(PlanExecutionOutput::Executed(_))), "{result:?}");
        let specs = runner.recorded();
        assert_eq!(
            specs.iter().map(|s| s.program.as_str()).collect::<Vec<_>>(),
            ["check", "agy", "lint", "check", "suite"]
        );
        let task = fs::canonicalize(dir.join("work/task"))?;
        for spec in specs {
            assert_eq!(
                spec.working_dir.as_ref().map(symbiote_adapter_cli::WorkingDir::as_str),
                task.to_str()
            );
        }
        let prompt = format!("{}\n{}", specs[1].args.as_slice().join(" "), specs[1].stdin.as_str());
        assert!(prompt.contains("Attempt: 1 of 1"));
        assert!(
            prompt
                .contains(&format!("gate_trial task=T-A cmd=`check regression` exit=code_{code}"))
        );
        assert!(prompt.contains(message));
        assert!(prompt.contains("baseline"));
        Ok(())
    }

    pub(crate) fn check_retry(dir: &Path, code: u8) -> io::Result<()> {
        let mut opts = fixture(dir, 2)?;
        opts.gate_config.as_mut().expect("gate config").max_tries = MaxTaskTries::DEFAULT;
        let mut runner = FakeProcessRunner::new();
        let failure = ProcessOutput::new(
            ProcessExit::Exited(ExitCode::new(code)),
            String::new(),
            "still broken".to_owned(),
        );
        runner.push_output(failure.clone());
        runner.push_stdout(agy_ok("first"));
        runner.push_stdout("");
        runner.push_output(failure);
        runner.push_stdout(agy_ok("second"));
        runner.push_stdout("");
        runner.push_error(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<2>() });
        runner.push_stdout(agy_ok("third"));
        for _ in 0..3 {
            runner.push_stdout("");
        }

        let result =
            execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});
        assert!(matches!(result, Ok(PlanExecutionOutput::Executed(_))), "{result:?}");
        let specs = runner.recorded();
        assert_eq!(
            specs.iter().map(|s| s.program.as_str()).collect::<Vec<_>>(),
            [
                "check", "agy", "lint", "check", "agy", "lint", "check", "agy", "lint", "check",
                "suite"
            ]
        );
        for (worker, expected) in [
            (1, "gate_trial task=T-A"),
            (4, "gate_failed task=T-A try=1/3"),
            (7, "gate_failed task=T-A try=2/3 exit=timed_out"),
        ] {
            let spec = &specs[worker];
            let prompt = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
            assert!(prompt.contains(expected), "{prompt}");
        }
        Ok(())
    }

    /// The trial did its part, so the end of the run must not name it as the reason.
    pub(crate) fn check_failed_work(dir: &Path, code: u8) -> io::Result<()> {
        let opts = fixture(dir, 2)?;
        let failure = ProcessOutput::new(
            ProcessExit::Exited(ExitCode::new(code)),
            String::new(),
            "still broken".to_owned(),
        );
        let mut runner = FakeProcessRunner::new();
        runner.push_output(failure.clone());
        runner.push_stdout(agy_ok("not fixed"));
        runner.push_stdout("");
        runner.push_output(failure);

        let result =
            execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});

        assert!(matches!(result, Err(AppError::SessionHalted(_))), "{result:?}");
        assert_eq!(
            runner.recorded().iter().map(|s| s.program.as_str()).collect::<Vec<_>>(),
            ["check", "agy", "lint", "check"]
        );
        Ok(())
    }

    #[test]
    fn does_not_blame_a_good_trial_for_work_that_failed() -> io::Result<()> {
        check_failed_work(&TempPlanDir::new("trial-work")?.path, 1)
    }

    /// A worker could change a gate in its own worktree, also if the plan is somewhere else.
    pub(crate) fn check_gate_in_worktree(dir: &Path, seconds: u16) -> io::Result<()> {
        let mut opts = fixture(dir, seconds)?;
        let worktree = fs::canonicalize(dir)?.join("elsewhere");
        fs::create_dir_all(&worktree)?;
        fs::write(
            dir.join("work/tasks.yaml"),
            format!(
                "tasks:\n- id: T-A\n  title: Fix\n  status: pending\n  git_worktree_path: {}\n",
                worktree.display()
            ),
        )?;
        opts.execution_mode = ExecutionMode::DryRun;
        let mut runner = FakeProcessRunner::new();
        let outside =
            execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});
        assert!(matches!(outside, Ok(PlanExecutionOutput::DryRun(_))), "{outside:?}");

        let spec = worktree.join("checks.json");
        fs::copy(dir.join("checks.json"), &spec)?;
        let gate_config = super::execute_plan_with_ports::options(&[
            "run-plan",
            &dir.join("work/tasks.yaml").to_string_lossy(),
            "--gate-spec",
            &spec.to_string_lossy(),
        ])?
        .gate_config;
        opts.gate_config = gate_config;
        let inside =
            execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});

        assert!(
            matches!(inside, Err(AppError::InvalidConfig { field: "gate_spec", .. })),
            "{inside:?}"
        );
        assert_eq!(runner.recorded(), []);
        Ok(())
    }

    #[test]
    fn refuses_a_gate_file_in_the_worktree_of_a_task() -> io::Result<()> {
        check_gate_in_worktree(&TempPlanDir::new("trial-inside")?.path, 1)
    }

    #[test]
    fn retries_post_work_failures_and_timeouts_without_repeating_the_trial() -> io::Result<()> {
        check_retry(&TempPlanDir::new("trial-retry")?.path, 1)
    }

    pub(crate) fn check_trial_binding(dir: &Path, seconds: u16) -> io::Result<()> {
        let mut opts = fixture(dir, seconds)?;
        opts.execution_mode = ExecutionMode::DryRun;
        let mut runner = FakeProcessRunner::new();
        let result =
            execute_plan_with_spawner(&opts, SyncRunnerSpawner(&mut runner), |_| {}, |_| {});
        let Ok(PlanExecutionOutput::DryRun(summary)) = result else {
            return Err(io::Error::other(format!("dry run failed: {result:?}")));
        };
        assert_eq!(runner.recorded(), []);
        let steps = summary.steps.as_slice();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0].kind(), PlanStepKind::GateTrial);
        assert_eq!(steps[0].attempt(), None);
        assert_eq!(steps[0].task(), None);
        assert_eq!(steps[0].joined_leaves(), None);
        assert_eq!(steps[0].title(), None);
        assert_eq!(steps[0].status(), None);
        assert_eq!(steps[0].depends_on(), []);
        assert_eq!(steps[0].git_branch(), None);
        let raw: Value = serde_json::from_str(&format_plan_dry_run(&summary, OutputFormat::Json))
            .map_err(io::Error::other)?;
        let workdir = fs::canonicalize(dir.join("work/task"))?;
        assert_eq!(
            raw["steps"][0],
            json!({
                "kind": "gate_trial", "task_id": "T-A", "command": "check regression",
                "transition_id": 1, "capability_id": 4073, "working_dir": workdir.to_string_lossy()
            })
        );
        let graph =
            super::super::types::load_plan_graph(&opts.plan_path).map_err(io::Error::other)?;
        let compiled = graph
            .compile_with_gate_trials(PlanFilter::All, MaxTaskTries::ONE, |_| 1)
            .map_err(io::Error::other)?;
        let missing = build_plan_router(&opts.plan_path, &compiled, opts.execution_mode);
        assert!(matches!(missing, Err(AppError::InvalidConfig { field: "gate_loop", detail })
            if detail == "missing marked command for task `T-A`"));
        Ok(())
    }

    #[cfg(feature = "sim")]
    pub(crate) fn check_deadline(dir: &Path, seconds: u16) -> io::Result<()> {
        use std::sync::Arc;
        use symbiote::execute_plan_with_spawner_and_clock;
        use symbiote_adapter_cli::StdProcessRunner;
        use symbiote_runtime::{ClockPort as _, ManualClock};
        use symbiote_sim::{SimChildScript, SimProcessControlPort};

        let mut opts = fixture(dir, seconds)?;
        opts.poll_ms = symbiote::PollIntervalMs::const_new::<60_000>();
        let clock = Arc::new(ManualClock::new());
        let mut children = SimProcessControlPort::new();
        children.push_child(SimChildScript::running());
        let runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            children.clone(),
            CliTimeoutSecs::MAX,
        );
        let mut failures = Vec::new();
        let result = execute_plan_with_spawner_and_clock(
            &opts,
            runner,
            Arc::clone(&clock),
            |wait| {
                let _ = clock.advance(wait);
            },
            |line| {
                let event: Value = serde_json::from_str(line).expect("progress");
                if event["event"] == "job_failed" {
                    failures.push(event);
                }
            },
        );

        assert_eq!(
            result,
            Err(AppError::InvalidConfig {
                field: "gate_spec",
                detail: "Gate `check regression` for task `T-A` timed out before work started."
                    .to_owned(),
            })
        );
        assert_eq!(clock.now().as_millis(), u64::from(seconds) * 1_000);
        assert_eq!(children.spawn_count(), 1);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["failure_class"], "timed_out");
        assert_eq!(failures[0]["diagnostic"], "execution exceeded timeout bound");
        Ok(())
    }

    #[cfg(feature = "sim")]
    #[test]
    fn stops_the_trial_at_its_own_deadline_before_the_next_poll() -> io::Result<()> {
        check_deadline(&TempPlanDir::new("trial-deadline")?.path, 1)
    }

    #[test]
    fn refuses_a_pass_timeout_launch_error_or_signal_before_work() -> io::Result<()> {
        check_refusals(&TempPlanDir::new("trial-refusal")?.path, 1)
    }

    #[test]
    fn gives_the_first_worker_the_trial_output_and_runs_every_gate_afterwards() -> io::Result<()> {
        check_first_attempt(&TempPlanDir::new("trial-start")?.path, 101, "test failed")
    }

    #[test]
    fn shows_a_trial_without_an_attempt_in_the_dry_run() -> io::Result<()> {
        check_trial_binding(&TempPlanDir::new("trial-dry")?.path, 60)
    }
}
