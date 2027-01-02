//! Unit tests for [`AnswerRule::DoneOrNotDone`] and one-time correction retries in CLI workers.

use std::collections::VecDeque;

use serde_json::json;
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, FailureKind, JobId};
use symbiote_runtime::{CancelSignal, ManualClock, WorkerPort as _, WorkerReport};

use super::make_job;
use crate::routing::{CapabilityTaskRouter, CliTaskRoute, TaskRoute, TaskRouteKey};
use crate::runner::{
    BoxedSpawnedProcess, CliTimeoutSecs, CommandSpec, ConfirmedTermination, ContainmentTier,
    FakeProcessRunner, ProcessError, ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner,
    ProcessSpawner, ProcessStopStatus, SpawnedProcess,
};
use crate::worker::{
    CliFailureClass, CliFailureDiagnostic, CliWorkerPort, ConcurrentCliWorkerPort,
};
use crate::{AnswerRule, ChildEnvPolicy, CliProviderConfig, MAX_PROMPT_BYTES};

const JOB: JobId = JobId::const_new::<7>();
const CAPABILITY: CapabilityId = CapabilityId::const_new::<1>();

fn answer(outcome: u16) -> ProcessOutput {
    padded_answer(outcome, 0)
}

/// An answer whose context item is `padding` bytes longer than [`answer`].
fn padded_answer(outcome: u16, padding: usize) -> ProcessOutput {
    let item = format!("said-{outcome}{}", "x".repeat(padding));
    let text = json!({
        "status": "SUCCESS",
        "structured_output": { "outcome": outcome, "context_delta": [item] }
    });
    ProcessOutput::new(ProcessExit::SUCCESS, text.to_string(), String::new())
}

/// A process failure leaving an unconfirmed stop handle that confirms termination on poll.
fn unconfirmed() -> ProcessFailure {
    let error = ProcessError::UnconfirmedTermination("EPERM".to_owned());
    let stop = Process { output: None, kill_fails: false };
    ProcessFailure::with_unconfirmed_stop(error, BoxedSpawnedProcess::new(Box::new(stop)))
}

struct Process {
    output: Option<ProcessOutput>,
    kill_fails: bool,
}

impl SpawnedProcess for Process {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(self.output.take())
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        if self.kill_fails { Err(ProcessError::IoFailed("EPERM".to_owned())) } else { Ok(()) }
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        let termination =
            ConfirmedTermination::from_output_reaped(ContainmentTier::ProcessGroupOnly);
        match self.output.take() {
            Some(output) => ProcessStopStatus::ConfirmedWithOutput { output, termination },
            None => ProcessStopStatus::ConfirmedStopped(termination),
        }
    }
}

struct Script {
    kill_fails: bool,
    runs: VecDeque<Option<u16>>,
    prompts: Vec<String>,
    padding: usize,
    unconfirmed_at_end: bool,
}

impl ProcessSpawner for Script {
    type Handle = Process;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Process, ProcessError> {
        self.prompts.push(prompt_of(spec));
        let run = self.runs.pop_front().ok_or(ProcessError::NoScriptedResponse)?;
        let output = run.map(|outcome| padded_answer(outcome, self.padding));
        Ok(Process { output, kill_fails: self.kill_fails })
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Process, ProcessFailure> {
        if self.unconfirmed_at_end && self.runs.is_empty() {
            self.prompts.push(prompt_of(spec));
            return Err(unconfirmed());
        }
        self.spawn_with_stop_handle(spec, timeout, budget_ms)
    }
}

fn prompt_of(spec: &CommandSpec) -> String {
    format!("{} {}", spec.args.as_slice().join(" "), spec.stdin.as_str())
}

type Worker = ConcurrentCliWorkerPort<Script, ManualClock>;

fn router(rule: AnswerRule) -> CapabilityTaskRouter {
    let mut router = CapabilityTaskRouter::new();
    let route = TaskRoute::Cli(CliTaskRoute::new(None, None).with_answer_rule(rule));
    let key = TaskRouteKey::for_job(&make_job(JOB, CAPABILITY, vec![]));
    assert_eq!(router.insert(key, route), Ok(None));
    router
}

fn config() -> CliProviderConfig {
    CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<5>())
}

fn started(runs: &[Option<u16>], rule: AnswerRule) -> Worker {
    started_with(runs, rule, false)
}

fn started_with(runs: &[Option<u16>], rule: AnswerRule, kill_fails: bool) -> Worker {
    started_script(script(runs, kill_fails), rule)
}

fn script(runs: &[Option<u16>], kill_fails: bool) -> Script {
    let runs = runs.iter().copied().collect();
    Script { kill_fails, runs, prompts: Vec::new(), padding: 0, unconfirmed_at_end: false }
}

fn started_script(script: Script, rule: AnswerRule) -> Worker {
    let mut worker =
        ConcurrentCliWorkerPort::with_clock(config(), script, ManualClock::new(), Vec::new())
            .with_task_router(router(rule));
    assert_eq!(worker.dispatch(make_job(JOB, CAPABILITY, vec![])), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: JOB }));
    worker
}

fn failed(reason: FailureKind) -> WorkerReport<String> {
    WorkerReport::Failed { job: JOB, reason }
}

fn cancel_signal() -> Option<CancelSignal> {
    EventId::try_new(1, 1).ok().map(CancelSignal::Requested)
}

fn context_of(report: Option<WorkerReport<String>>) -> Option<Vec<String>> {
    match report {
        Some(WorkerReport::Succeeded { context_delta, .. }) => Some(context_delta),
        _ => None,
    }
}

#[test]
fn the_second_answer_counts_and_its_prompt_quotes_the_first() {
    let mut worker = started(&[Some(9), Some(1)], AnswerRule::DoneOrNotDone);
    assert_eq!(worker.poll_report(), None, "the job goes on with a second run");
    assert_eq!(worker.in_flight_count(), 1);
    assert_eq!(context_of(worker.poll_report()), Some(vec!["said-1".to_owned()]));
    let prompts = &worker.spawner().prompts;
    assert_eq!(prompts.len(), 2);
    assert!(!prompts[0].contains("## Correction"));
    assert!(prompts[1].contains("`outcome` 9") && prompts[1].contains("said-9"));
}

#[test]
fn outcome_0_is_asked_again_too() {
    let mut worker = started(&[Some(0), Some(1)], AnswerRule::DoneOrNotDone);
    assert_eq!(worker.poll_report(), None);
    assert_eq!(context_of(worker.poll_report()), Some(vec!["said-1".to_owned()]));
}

#[test]
fn there_is_no_third_ask() {
    let mut worker = started(&[Some(9), Some(3), Some(1)], AnswerRule::DoneOrNotDone);
    assert_eq!(worker.poll_report(), None);
    assert_eq!(worker.poll_report(), Some(failed(FailureKind::ValidationRejected)));
    assert_eq!((worker.spawner().prompts.len(), worker.in_flight_count()), (2, 0));
    let summary = worker.failure_diagnostic(JOB).map(CliFailureDiagnostic::summary);
    assert_eq!(summary, Some("the provider answered `outcome` 3"));
}

#[test]
fn not_done_fails_at_once() {
    let mut worker = started(&[Some(2), Some(1)], AnswerRule::DoneOrNotDone);
    assert_eq!(worker.poll_report(), Some(WorkerReport::NotDone { job: JOB }));
    assert_eq!(worker.spawner().prompts.len(), 1);
    let class = worker.failure_diagnostic(JOB).map(CliFailureDiagnostic::class);
    assert_eq!(class, Some(CliFailureClass::ProviderError));
}

#[test]
fn without_the_rule_another_outcome_succeeds_and_the_prompt_has_no_rule() {
    let mut worker = started(&[Some(9)], AnswerRule::AnyOutcome);
    assert_eq!(context_of(worker.poll_report()), Some(vec!["said-9".to_owned()]));
    assert!(!worker.spawner().prompts[0].contains("## Outcome"));
}

#[test]
fn both_runs_share_the_time_limit_and_the_telemetry_counts_both() {
    let mut worker = started(&[Some(9), None], AnswerRule::DoneOrNotDone);
    let _ = worker.clock().advance_millis(3_000);
    assert_eq!(worker.poll_report(), None);
    let _ = worker.clock().advance_millis(1_999);
    assert_eq!(worker.poll_report(), None);
    let _ = worker.clock().advance_millis(1);
    assert_eq!(worker.poll_report(), Some(failed(FailureKind::TimedOut)));
    let elapsed = worker.completed_job_telemetry(JOB).map(|telemetry| telemetry.elapsed_ms);
    assert_eq!(elapsed, Some(5_000));
}

#[test]
fn a_cancel_stops_the_second_run() {
    let checked = cancel_signal().map(|signal| {
        let mut worker = started(&[Some(9), None], AnswerRule::DoneOrNotDone);
        assert_eq!(worker.poll_report(), None);
        worker.send_cancel(JOB, signal);
        assert!(matches!(worker.poll_report(), Some(WorkerReport::CancelAcknowledged { .. })));
        assert_eq!(worker.poll_report(), Some(failed(FailureKind::Cancelled)));
        assert_eq!(worker.in_flight_count(), 0);
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn a_cancelled_job_is_neither_done_nor_asked_again_after_a_refused_answer() {
    let checked = cancel_signal().map(|signal| {
        let mut worker = started(&[Some(9), Some(1)], AnswerRule::DoneOrNotDone);
        worker.send_cancel(JOB, signal);
        assert_eq!(worker.poll_report(), Some(failed(FailureKind::ValidationRejected)));
        assert_eq!((worker.spawner().prompts.len(), worker.in_flight_count()), (1, 0));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn a_refused_answer_that_comes_while_the_job_is_being_stopped_is_not_asked_again() {
    let checked = cancel_signal().map(|signal| {
        let mut worker = started_with(&[Some(9), Some(1)], AnswerRule::DoneOrNotDone, true);
        worker.send_cancel(JOB, signal);
        assert_eq!(worker.in_flight_count(), 1, "the kill failed, so the stop goes on");
        assert_eq!(worker.poll_report(), Some(failed(FailureKind::ValidationRejected)));
        assert_eq!((worker.spawner().prompts.len(), worker.in_flight_count()), (1, 0));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn a_second_run_that_cannot_start_fails_the_job() {
    let mut worker = started(&[Some(9)], AnswerRule::DoneOrNotDone);
    assert!(matches!(worker.poll_report(), Some(WorkerReport::Failed { job, .. }) if job == JOB));
    let class = worker.failure_diagnostic(JOB).map(CliFailureDiagnostic::class);
    assert_eq!((class, worker.in_flight_count()), (Some(CliFailureClass::PollFailed), 0));
    assert!(worker.completed_job_telemetry(JOB).is_some());
}

#[test]
fn a_refused_answer_is_not_asked_again_if_the_second_prompt_would_be_too_long() {
    let mut oversized_script = script(&[Some(9), Some(1)], false);
    oversized_script.padding = MAX_PROMPT_BYTES;
    let mut worker = started_script(oversized_script, AnswerRule::DoneOrNotDone);
    assert_eq!(worker.poll_report(), Some(failed(FailureKind::ValidationRejected)));
    assert_eq!((worker.spawner().prompts.len(), worker.in_flight_count()), (1, 0));
    let summary = worker.failure_diagnostic(JOB).map(CliFailureDiagnostic::summary);
    assert_eq!(summary, Some("the provider answered `outcome` 9"));

    // Measure baseline correction prompt length (excluding leading flags and trailing space),
    // then size padding so the combined agy correction lands at exactly 131_064 bytes
    // (<= 131_072 PromptText, > 131_063 agy argv cap).
    let mut probe_worker = started(&[Some(9), Some(1)], AnswerRule::DoneOrNotDone);
    assert_eq!(probe_worker.poll_report(), None);
    assert!(probe_worker.poll_report().is_some());
    let base_correction_len = probe_worker.spawner().prompts[1]
        .split_once("--print=")
        .map_or(0, |(_, tail)| tail.len() - 1);
    assert!(base_correction_len > 0 && base_correction_len < crate::MAX_AGY_PRINT_PROMPT_BYTES);

    let mut agy_near = script(&[Some(9), Some(1)], false);
    agy_near.padding = crate::MAX_AGY_PRINT_PROMPT_BYTES - base_correction_len + 1;
    let mut agy_worker = started_script(agy_near, AnswerRule::DoneOrNotDone);
    assert_eq!(agy_worker.poll_report(), Some(failed(FailureKind::ValidationRejected)));
    assert_eq!((agy_worker.spawner().prompts.len(), agy_worker.in_flight_count()), (1, 0));
    assert_eq!(
        agy_worker.failure_diagnostic(JOB).map(CliFailureDiagnostic::summary),
        Some("the provider answered `outcome` 9")
    );
}

#[test]
fn a_second_run_whose_start_leaves_an_unconfirmed_process_is_held_until_its_stop() {
    let mut script = script(&[Some(9)], false);
    script.unconfirmed_at_end = true;
    let mut worker = started_script(script, AnswerRule::DoneOrNotDone);
    assert_eq!(worker.poll_report(), None, "the second start may have left a process");
    assert_eq!((worker.spawner().prompts.len(), worker.in_flight_count()), (2, 1));
    assert!(worker.spawner().prompts[1].contains("## Correction"));
    assert_eq!(worker.poll_report(), Some(failed(FailureKind::CapabilityError)));
    let class = worker.failure_diagnostic(JOB).map(CliFailureDiagnostic::class);
    assert_eq!((class, worker.in_flight_count()), (Some(CliFailureClass::PollFailed), 0));
}

struct Answers {
    outcomes: VecDeque<u16>,
    padding: usize,
    calls: usize,
}

impl ProcessRunner for Answers {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.calls += 1;
        let unconfirmed_err = || ProcessError::UnconfirmedTermination("EPERM".to_owned());
        let outcome = self.outcomes.pop_front().ok_or_else(unconfirmed_err)?;
        Ok(padded_answer(outcome, self.padding))
    }

    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.run(spec).map(Some).map_err(|_| unconfirmed())
    }
}

fn blocking<R: ProcessRunner>(runner: R) -> CliWorkerPort<R, ManualClock> {
    let mut worker = CliWorkerPort::with_clock(config(), runner, ManualClock::new(), Vec::new())
        .with_task_router(router(AnswerRule::DoneOrNotDone));
    assert_eq!(worker.dispatch(make_job(JOB, CAPABILITY, vec![])), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: JOB }));
    worker
}

fn run_blocking(outcomes: &[u16]) -> (Option<WorkerReport<String>>, usize) {
    let runs = outcomes.iter().map(|outcome| Ok(answer(*outcome))).collect::<Vec<_>>();
    let mut worker = blocking(FakeProcessRunner::with_responses(runs));
    (worker.poll_report(), worker.runner().recorded().len())
}

#[test]
fn the_blocking_worker_does_not_ask_again_if_the_second_prompt_would_be_too_long() {
    let outcomes = VecDeque::from([9, 1]);
    let mut worker = blocking(Answers { outcomes, padding: MAX_PROMPT_BYTES, calls: 0 });
    assert_eq!(worker.poll_report(), Some(failed(FailureKind::ValidationRejected)));
    assert_eq!(worker.runner().calls, 1);
    let summary = worker.failure_diagnostic(JOB).map(CliFailureDiagnostic::summary);
    assert_eq!(summary, Some("the provider answered `outcome` 9"));
}

#[test]
fn the_blocking_worker_holds_a_second_run_whose_process_may_still_run() {
    let mut worker = blocking(Answers { outcomes: VecDeque::from([9]), padding: 0, calls: 0 });
    assert_eq!(worker.poll_report(), None, "the second run may have left a process");
    assert_eq!(worker.runner().calls, 2);
    assert_eq!(worker.poll_report(), Some(failed(FailureKind::CapabilityError)));
    let class = worker.failure_diagnostic(JOB).map(CliFailureDiagnostic::class);
    assert_eq!(class, Some(CliFailureClass::PollFailed));
}

#[test]
fn the_blocking_worker_asks_once_more_and_not_again() {
    let (report, calls) = run_blocking(&[9, 1]);
    assert_eq!((context_of(report), calls), (Some(vec!["said-1".to_owned()]), 2));
    assert_eq!(run_blocking(&[9, 9, 1]), (Some(failed(FailureKind::ValidationRejected)), 2));
    assert_eq!(run_blocking(&[1, 1]).1, 1);

    // Codex DoneOrNotDone routes also construct FirstAsk for second-ask correction retries.
    let mut codex_runner = FakeProcessRunner::new();
    codex_runner.push_stdout(
        r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"{\"outcome\":9,\"context_delta\":[]}"}}"#,
    );
    codex_runner.push_stdout(
        r#"{"type":"item.completed","item":{"id":"m2","type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"codex-fixed\"]}"}}"#,
    );
    let mut codex_worker = CliWorkerPort::with_clock(
        CliProviderConfig::codex(),
        codex_runner,
        ManualClock::new(),
        Vec::new(),
    )
    .with_task_router(router(AnswerRule::DoneOrNotDone));
    assert_eq!(codex_worker.dispatch(make_job(JOB, CAPABILITY, vec![])), Ok(()));
    assert_eq!(codex_worker.poll_report(), Some(WorkerReport::Started { job: JOB }));
    assert_eq!(context_of(codex_worker.poll_report()), Some(vec!["codex-fixed".to_owned()]));
    assert_eq!(codex_worker.runner().recorded().len(), 2);
}

#[test]
fn the_blocking_worker_fails_second_run_with_timeout_if_first_spent_all_budget() {
    use std::sync::Arc;

    struct SlowFirstRunner {
        clock: Arc<ManualClock>,
        calls: usize,
    }

    impl ProcessRunner for SlowFirstRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.calls += 1;
            // Consume 4_999 ms during the first run so the first run finishes before the 5s
            // limit, then advance 1 ms on check? Actually advance 4_999 ms -> first run completes,
            // then second_run gets 1 ms. To exhaust before second_run, advance during first run
            // past deadline? No, that times out the first run. Instead advance to 4_999 ms on
            // first run and have second run consume the last 1 ms.
            if self.calls == 1 {
                let _ = self.clock.advance_millis(4_999);
                Ok(answer(9))
            } else {
                let _ = self.clock.advance_millis(1);
                Ok(answer(1))
            }
        }
    }

    let clock = Arc::new(ManualClock::new());
    let mut worker = CliWorkerPort::with_clock(
        config(),
        SlowFirstRunner { clock: Arc::clone(&clock), calls: 0 },
        clock,
        Vec::new(),
    )
    .with_task_router(router(AnswerRule::DoneOrNotDone));
    assert_eq!(worker.dispatch(make_job(JOB, CAPABILITY, vec![])), Ok(()));
    assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: JOB }));
    assert_eq!(worker.poll_report(), Some(failed(FailureKind::TimedOut)));
    assert_eq!(worker.runner().calls, 2);
}
