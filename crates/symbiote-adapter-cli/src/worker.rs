//! `WorkerPort` implementation driving local `agy` and `codex` CLIs through [`ProcessRunner`].

use std::collections::{BTreeSet, VecDeque};

use symbiote_atlas::PatternId;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_runtime::{DispatchedJob, WorkerError, WorkerPort, WorkerReport};

use crate::envelope::{parse_provider_response, render_job_prompt};
use crate::provider::{
    CliGatewayError, CliProviderConfig, PromptText, build_command_spec, extract_cli_assistant_text,
};
use crate::runner::ProcessRunner;

/// [`WorkerPort`] adapter that executes atomic `Job`s through a local CLI provider.
///
/// Defers subprocess invocation until [`WorkerPort::poll_report`] drains the
/// queued `Started` report so pre-execution [`WorkerPort::send_cancel`] calls
/// emit `CancelAcknowledged` and `Failed(Cancelled)` without spawning any child
/// process.
#[derive(Debug)]
pub struct CliWorkerPort<R> {
    config: CliProviderConfig,
    runner: R,
    catalog_ids: Vec<PatternId>,
    pending: VecDeque<DispatchedJob<String>>,
    reports: VecDeque<WorkerReport<String>>,
    cancelled: BTreeSet<JobId>,
}

impl<R> CliWorkerPort<R> {
    /// Construct a [`CliWorkerPort`] with provider configuration, runner, and catalog IDs.
    #[must_use]
    pub const fn new(config: CliProviderConfig, runner: R, catalog_ids: Vec<PatternId>) -> Self {
        Self {
            config,
            runner,
            catalog_ids,
            pending: VecDeque::new(),
            reports: VecDeque::new(),
            cancelled: BTreeSet::new(),
        }
    }

    /// Borrow the active [`CliProviderConfig`].
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &CliProviderConfig {
        &self.config
    }

    /// Borrow the injected [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner(&self) -> &R {
        &self.runner
    }

    /// Mutably borrow the injected [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner_mut(&mut self) -> &mut R {
        &mut self.runner
    }

    /// Return the registered `PatternId` list advertised in rendered prompts.
    #[inline]
    #[must_use]
    pub fn catalog_ids(&self) -> &[PatternId] {
        &self.catalog_ids
    }

    /// Replace the advertised `PatternId` list included in subsequent prompts.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Return the number of dispatched `Job`s still waiting to execute.
    #[inline]
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

impl<R: ProcessRunner> CliWorkerPort<R> {
    fn execute_job(&mut self, job: &DispatchedJob<String>) -> WorkerReport<String> {
        let Ok(prompt) = PromptText::try_new(render_job_prompt(job, &self.catalog_ids)) else {
            return WorkerReport::Failed {
                job: job.job_id,
                reason: FailureKind::ValidationRejected,
            };
        };
        let spec = build_command_spec(&self.config, &prompt);

        let Ok(output) = self.runner.run(&spec) else {
            return WorkerReport::Failed { job: job.job_id, reason: FailureKind::CapabilityError };
        };

        if !output.exit.is_success() {
            return WorkerReport::Failed { job: job.job_id, reason: FailureKind::CapabilityError };
        }

        let assistant_text = match extract_cli_assistant_text(self.config.provider, &output.stdout)
        {
            Ok(text) => text,
            Err(CliGatewayError::ProviderReportedError(_)) => {
                return WorkerReport::Failed {
                    job: job.job_id,
                    reason: FailureKind::CapabilityError,
                };
            }
            Err(
                CliGatewayError::EmptyOutput
                | CliGatewayError::MalformedProviderOutput(_)
                | CliGatewayError::MissingAssistantText,
            ) => {
                return WorkerReport::Failed {
                    job: job.job_id,
                    reason: FailureKind::ValidationRejected,
                };
            }
        };

        match parse_provider_response(&assistant_text) {
            Ok(parsed) => WorkerReport::Succeeded {
                job: job.job_id,
                outcome: parsed.outcome,
                context_delta: parsed.context_delta.items().to_vec(),
                expansion: parsed.expansion,
            },
            Err(_) => {
                WorkerReport::Failed { job: job.job_id, reason: FailureKind::ValidationRejected }
            }
        }
    }
}

impl<R: ProcessRunner> WorkerPort<String> for CliWorkerPort<R> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending.push_back(job);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId) {
        let _inserted = self.cancelled.insert(job);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }

        let job = self.pending.pop_front()?;
        if self.cancelled.remove(&job.job_id) {
            self.reports.push_back(WorkerReport::Failed {
                job: job.job_id,
                reason: FailureKind::Cancelled,
            });
            return Some(WorkerReport::CancelAcknowledged { job: job.job_id });
        }

        Some(self.execute_job(&job))
    }
}

#[cfg(test)]
mod tests {
    use symbiote_atlas::{PatternId, sequence};
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{DispatchedJob, ExpansionProposal, WorkerPort, WorkerReport};

    use super::CliWorkerPort;
    use crate::provider::{CliProviderConfig, CliProviderKind};
    use crate::runner::{ExitCode, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput};

    fn make_job(
        job_id: JobId,
        capability: CapabilityId,
        items: Vec<&str>,
    ) -> DispatchedJob<String> {
        let ctx = Context::try_new(items.into_iter().map(ToOwned::to_owned).collect())
            .unwrap_or_default();
        DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(capability, ctx),
        }
    }

    mod cli_worker_port {
        use super::*;

        #[test]
        fn exposes_accessors_and_updates_catalog_ids() {
            let mut port =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
            assert_eq!(port.config().provider, CliProviderKind::Agy);
            assert_eq!(port.runner().remaining(), 0);
            port.runner_mut().push_stdout("ok");
            assert_eq!(port.runner().remaining(), 1);
            assert_eq!(port.catalog_ids(), &[]);
            assert_eq!(port.pending_count(), 0);

            if let Ok(pid) = PatternId::try_new("core/expand".to_owned()) {
                port.set_catalog_ids(vec![pid.clone()]);
                assert_eq!(port.catalog_ids(), &[pid]);
            }
        }

        mod worker_port {
            use super::*;

            #[test]
            fn executes_agy_and_codex_success_with_inline_expansion() {
                let wf = sequence(vec![CapabilityId::const_new::<9>()]);
                let checked = wf.ok().and_then(|workflow| {
                    let wf_json = serde_json::to_value(&workflow).ok()?;
                    let payload = serde_json::json!({
                        "outcome": 1,
                        "context_delta": ["step-done"],
                        "expansion": { "InlineWorkflow": wf_json }
                    });
                    let agy_receipt = serde_json::json!({
                        "status": "SUCCESS",
                        "conversation_id": "conv-1",
                        "structured_output": payload
                    });

                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout(agy_receipt.to_string());
                    let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());

                    let job = make_job(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<2>(),
                        vec!["seed"],
                    );
                    assert_eq!(port.dispatch(job), Ok(()));
                    assert_eq!(port.pending_count(), 1);
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                    );
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<1>(),
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["step-done".to_owned()],
                            expansion: Some(ExpansionProposal::Inline(workflow)),
                        })
                    );
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.runner().recorded().len(), 1);
                    Some(())
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn maps_spawn_nonzero_provider_error_and_validation_failures_accurately() {
                let mut runner = FakeProcessRunner::new();
                // Job 1: spawn failure -> CapabilityError.
                runner.push_error(ProcessError::SpawnFailed {
                    program: "codex".to_owned(),
                    detail: "missing".to_owned(),
                });
                // Job 2: non-zero exit -> CapabilityError.
                runner.push_output(ProcessOutput {
                    exit: ProcessExit::Exited(ExitCode::const_new::<1>()),
                    stdout: String::new(),
                    stderr: "failed".to_owned(),
                });
                // Job 3: provider-reported error in JSONL -> CapabilityError.
                runner.push_stdout(r#"{"type":"error","message":"quota exceeded"}"#);
                // Job 4: empty stdout -> ValidationRejected.
                runner.push_stdout("   ");
                // Job 5: malformed ProviderResponseDto JSON -> ValidationRejected.
                runner.push_stdout(
                    r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":0,\"context_delta\":[]}"}}"#,
                );

                let mut port = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new());
                let expected = [
                    (JobId::const_new::<1>(), FailureKind::CapabilityError),
                    (JobId::const_new::<2>(), FailureKind::CapabilityError),
                    (JobId::const_new::<3>(), FailureKind::CapabilityError),
                    (JobId::const_new::<4>(), FailureKind::ValidationRejected),
                    (JobId::const_new::<5>(), FailureKind::ValidationRejected),
                ];

                for (job_id, reason) in expected {
                    assert_eq!(
                        port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason })
                    );
                }
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.runner().recorded().len(), 5);
            }

            #[test]
            fn pre_execution_cancel_emits_cancel_acknowledged_and_failed_without_spawning() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[]}"}"#,
                );
                let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());

                let job_id = JobId::const_new::<11>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                port.send_cancel(job_id);

                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: job_id })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.runner().recorded(), []);
                assert_eq!(port.runner().remaining(), 1);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{DispatchedJob, WorkerPort, WorkerReport};

    use super::CliWorkerPort;
    use crate::provider::CliProviderConfig;
    use crate::runner::{ExitCode, FakeProcessRunner, ProcessExit, ProcessOutput};

    mod cli_worker_port {
        use super::*;

        proptest! {
            #[test]
            fn valid_outcomes_succeed_and_invalid_outcomes_fail_validation(
                raw_outcome in any::<u16>(),
                use_codex in any::<bool>(),
            ) {
                let valid = (1..=1024).contains(&raw_outcome);
                let inner_json = format!("{{\"outcome\":{raw_outcome},\"context_delta\":[\"p\"]}}");
                let (cfg, stdout) = if use_codex {
                    let event = serde_json::json!({
                        "type": "item.completed",
                        "item": { "type": "agent_message", "text": inner_json }
                    });
                    (CliProviderConfig::codex(), event.to_string())
                } else {
                    let receipt = serde_json::json!({
                        "status": "SUCCESS",
                        "response": inner_json
                    });
                    (CliProviderConfig::agy(), receipt.to_string())
                };

                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(stdout);
                let mut port = CliWorkerPort::new(cfg, runner, Vec::new());

                let job_id = JobId::const_new::<1>();
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                };
                prop_assert_eq!(port.dispatch(job), Ok(()));
                prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                let second = port.poll_report();
                if valid {
                    let matched = matches!(
                        second,
                        Some(WorkerReport::Succeeded { outcome, .. })
                            if outcome.into_inner() == raw_outcome
                    );
                    prop_assert!(matched);
                } else {
                    prop_assert_eq!(
                        second,
                        Some(WorkerReport::Failed {
                            job: job_id,
                            reason: FailureKind::ValidationRejected,
                        })
                    );
                }
            }

            #[test]
            fn nonzero_exit_always_maps_to_capability_error(raw_code in 1u8..=255) {
                if let Ok(code) = ExitCode::try_new(raw_code) {
                    let mut runner = FakeProcessRunner::new();
                    runner.push_output(ProcessOutput {
                        exit: ProcessExit::Exited(code),
                        stdout: r#"{"outcome":1,"context_delta":[]}"#.to_owned(),
                        stderr: "nonzero".to_owned(),
                    });
                    let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
                    let job_id = JobId::const_new::<2>();
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    };
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed {
                            job: job_id,
                            reason: FailureKind::CapabilityError,
                        })
                    );
                }
            }
        }
    }
}
