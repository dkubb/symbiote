use core::str::FromStr;

use proptest::prelude::*;
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, ScopeInstanceId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport};

use super::{
    CliFailureClass, CliFailureDiagnostic, CliFailureSummary, CliWorkerPort,
    ConcurrentCliWorkerPort,
};
use crate::provider::CliProviderConfig;
use crate::routing::{
    CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
};
use crate::runner::{ExitCode, FakeProcessRunner, ProcessExit, ProcessOutput, WorkingDir};

mod cli_failure_class {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_every_member_and_maps_to_non_empty_default_summary(
            idx in 0usize..CliFailureClass::members().len(),
        ) {
            let class = CliFailureClass::members()[idx];
            prop_assert_eq!(CliFailureClass::parse(class.as_str()), Ok(class));
            prop_assert_eq!(CliFailureClass::verus_from_index(idx), Some(class));
            prop_assert!(!class.default_summary().is_empty());
            prop_assert!(!class.default_summary().contains('\n'));
            let exit = (class == CliFailureClass::ProcessExit)
                .then_some(ProcessExit::Signaled);
            let diag = CliFailureDiagnostic::try_new(class, exit, None);
            prop_assert!(diag.is_ok());
            if let Ok(diag) = diag {
                prop_assert_eq!(diag.class(), class);
                prop_assert_eq!(diag.reason(), class.failure_kind());
                prop_assert_eq!(diag.summary(), class.default_summary());
            }
        }
    }
}

mod cli_failure_diagnostic {
    use super::*;

    proptest! {
        #[test]
        fn enforces_exit_invariant_and_preserves_valid_diagnostics(
            idx in 0usize..CliFailureClass::members().len(),
            raw_code in prop::option::of(0u8..=255),
            raw_detail in prop::option::of("[a-zA-Z0-9 _.:/-]{1,64}"),
        ) {
            let class = CliFailureClass::members()[idx];
            let exit = raw_code.map(ExitCode::new).map(ProcessExit::Exited);
            let detail = raw_detail.and_then(|s| CliFailureSummary::try_new(s).ok());
            let res = CliFailureDiagnostic::try_new(class, exit, detail.clone());
            let expected_ok = match class {
                CliFailureClass::ProcessExit => exit.is_some_and(|e| !e.is_success()),
                _ => exit.is_none(),
            };
            prop_assert_eq!(res.is_ok(), expected_ok);
            if let Ok(diag) = res {
                prop_assert_eq!(diag.class(), class);
                prop_assert_eq!(diag.reason(), class.failure_kind());
                prop_assert_eq!(diag.exit(), exit);
                prop_assert_eq!(diag.detail(), detail.as_ref());
                let expected_summary =
                    detail.as_ref().map_or(class.default_summary(), CliFailureSummary::as_str);
                prop_assert_eq!(diag.summary(), expected_summary);
            }
        }
    }
}

mod cli_failure_summary {
    use super::*;

    fn valid_summary_text() -> impl Strategy<Value = String> {
        "[a-zA-Z0-9_.:/-]([a-zA-Z0-9 _.:/-]{0,62}[a-zA-Z0-9_.:/-])?"
    }

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn trims_ascii_padding_and_rejects_control_or_empty_inputs(
                core_text in valid_summary_text(),
                left_pad in "[ \t]{0,4}",
                right_pad in "[ \t]{0,4}",
                bad_ctrl in prop::sample::select(vec!['\n', '\r', '\0']),
            ) {
                let padded = format!("{left_pad}{core_text}{right_pad}");
                let expected = padded.trim_ascii().to_owned();
                let parsed = CliFailureSummary::try_new(padded);
                prop_assert_eq!(
                    parsed.as_ref().map(CliFailureSummary::as_str),
                    Ok(expected.as_str())
                );
                let blank = format!("{left_pad}{right_pad}");
                let with_ctrl = format!("{core_text}{bad_ctrl}x");
                prop_assert!(CliFailureSummary::try_new(blank).is_err());
                prop_assert!(CliFailureSummary::try_new(with_ctrl).is_err());
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn matches_trimmed_input(
                core_text in valid_summary_text(),
                pad in "[ ]{0,3}",
            ) {
                let raw = format!("{pad}{core_text}{pad}");
                let expected = raw.trim_ascii().to_owned();
                let summary = CliFailureSummary::try_new(raw);
                prop_assert_eq!(
                    summary.as_ref().map(CliFailureSummary::as_str),
                    Ok(expected.as_str())
                );
            }
        }
    }

    mod as_inner {
        use super::*;

        proptest! {
            #[test]
            fn borrows_same_string_as_as_str(core_text in valid_summary_text()) {
                let summary = CliFailureSummary::try_new(core_text.clone());
                prop_assert_eq!(
                    summary.as_ref().map(|item| item.as_inner().as_str()),
                    Ok(core_text.as_str())
                );
            }
        }
    }

    mod into_inner {
        use super::*;

        proptest! {
            #[test]
            fn yields_trimmed_owned_string(
                core_text in valid_summary_text(),
                pad in "[ ]{0,3}",
            ) {
                let raw = format!("{pad}{core_text}{pad}");
                let expected = raw.trim_ascii().to_owned();
                let summary = CliFailureSummary::try_new(raw);
                prop_assert_eq!(summary.map(CliFailureSummary::into_inner), Ok(expected));
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_as_str(core_text in valid_summary_text()) {
                    let summary = CliFailureSummary::try_new(core_text.clone());
                    prop_assert_eq!(
                        summary.as_ref().map(AsRef::as_ref),
                        Ok(core_text.as_str())
                    );
                }
            }
        }
    }

    mod core {
        use super::*;

        mod str {
            use super::*;

            mod from_str {
                use super::*;

                proptest! {
                    #[test]
                    fn agrees_with_try_new(
                        raw in "[a-zA-Z0-9 _.:/\\r\\n-]{0,32}",
                    ) {
                        prop_assert_eq!(
                            CliFailureSummary::from_str(&raw),
                            CliFailureSummary::try_new(raw.clone())
                        );
                    }
                }
            }
        }

        mod fmt {
            use super::*;

            mod display {
                use super::*;

                mod fmt {
                    use super::*;

                    proptest! {
                        #[test]
                        fn formats_identically_to_as_str(
                            core_text in valid_summary_text(),
                            pad in "[ ]{0,3}",
                        ) {
                            let raw = format!("{pad}{core_text}{pad}");
                            let expected = raw.trim_ascii().to_owned();
                            let summary = CliFailureSummary::try_new(raw);
                            prop_assert_eq!(
                                summary.as_ref().map(ToString::to_string),
                                Ok(expected)
                            );
                        }
                    }
                }
            }
        }
    }

    mod try_from {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_try_new_for_str(
                    raw in "[a-zA-Z0-9 _.:/\\r\\n-]{0,32}",
                ) {
                    let expected = CliFailureSummary::try_new(raw.clone());
                    prop_assert_eq!(CliFailureSummary::try_from(raw.as_str()), expected);
                }
            }
        }

        mod string {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_try_new_for_string(
                    raw in "[a-zA-Z0-9 _.:/\\r\\n-]{0,32}",
                ) {
                    let expected = CliFailureSummary::try_new(raw.clone());
                    prop_assert_eq!(CliFailureSummary::try_from(raw), expected);
                }
            }
        }
    }
}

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
                deadline_epoch_ms: None,
            };
            prop_assert_eq!(port.dispatch(job), Ok(()));
            prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            let second = port.poll_report();
            if valid {
                let matched = matches!(
                    second,
                    Some(WorkerReport::Succeeded { outcome, .. })
                        if outcome.as_u16() == raw_outcome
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
            let code = ExitCode::new(raw_code);
            let mut runner = FakeProcessRunner::new();
            runner.push_output(ProcessOutput::new(
                ProcessExit::Exited(code),
                r#"{"outcome":1,"context_delta":[]}"#,
                "nonzero",
            ));
            let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
            let job_id = JobId::const_new::<2>();
            let job = DispatchedJob {
                job_id,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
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
            let diag = port.failure_diagnostic(job_id);
            prop_assert_eq!(
                diag.map(CliFailureDiagnostic::class),
                Some(CliFailureClass::ProcessExit)
            );
            prop_assert_eq!(
                diag.and_then(CliFailureDiagnostic::exit),
                Some(ProcessExit::Exited(code))
            );
            let expected_summary = format!("exit code {raw_code}");
            prop_assert_eq!(
                diag.map(CliFailureDiagnostic::summary),
                Some(expected_summary.as_str())
            );
        }

        #[test]
        fn durable_poll_redelivers_until_acknowledged_for_any_job_id(
            raw_job in 1u64..=10_000,
            use_concurrent in any::<bool>(),
        ) {
            if let Some(job_id) = JobId::try_from_u64(raw_job) {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"p\"]}"}"#,
                );
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<1>(),
                        Context::empty(),
                    ),
                    deadline_epoch_ms: None,
                };
                if use_concurrent {
                    let mut port = ConcurrentCliWorkerPort::from_runner(
                        CliProviderConfig::agy(),
                        runner,
                        Vec::new(),
                    );
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    let first = port.poll_durable_report();
                    prop_assert_eq!(first.clone(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(port.poll_durable_report(), first);
                    port.acknowledge_report(job_id);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    let terminal = loop {
                        if let Some(report) = port.poll_durable_report() {
                            break report;
                        }
                        prop_assert!(
                            std::time::Instant::now() < deadline,
                            "timed out waiting for concurrent durable terminal report"
                        );
                        std::thread::yield_now();
                    };
                    prop_assert_eq!(port.poll_durable_report(), Some(terminal));
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    port.acknowledge_report(job_id);
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
                } else {
                    let mut port =
                        CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    let first = port.poll_durable_report();
                    prop_assert_eq!(first.clone(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(port.poll_durable_report(), first);
                    port.acknowledge_report(job_id);
                    let terminal = port.poll_durable_report();
                    prop_assert!(terminal.is_some());
                    prop_assert_eq!(port.poll_durable_report(), terminal);
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    port.acknowledge_report(job_id);
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
                }
            }
        }

        #[test]
        fn root_routes_never_hijack_non_root_scopes_or_mismatched_transitions(
            scope_raw in 1u64..=6,
            tr_raw in 1u16..=6,
            use_concurrent in any::<bool>(),
        ) {
            if let (Some(scope), Some(transition), Ok(worktree_dir)) = (
                ScopeInstanceId::try_from_u64(scope_raw),
                TransitionId::try_from_u16(tr_raw),
                WorkingDir::try_new("/workspace/root-wt".to_owned()),
            ) {
                let cap_syn = CapabilityId::const_new::<1>();
                let cap_cli = CapabilityId::const_new::<2>();
                let mut router = CapabilityTaskRouter::new();
                drop(router.insert(
                    TaskRouteKey::root(TransitionId::const_new::<1>(), cap_syn),
                    TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<9>())),
                ));
                drop(router.insert(
                    TaskRouteKey::root(TransitionId::const_new::<2>(), cap_cli),
                    TaskRoute::Cli(CliTaskRoute::with_working_dir(worktree_dir.clone())),
                ));

                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"cli\"]}"}"#,
                );
                runner.push_stdout(
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"cli\"]}"}"#,
                );

                let syn_job = DispatchedJob {
                    job_id: JobId::const_new::<1>(),
                    scope,
                    transition,
                    input: EffectiveInput::new(cap_syn, Context::empty()),
                    deadline_epoch_ms: None,
                };
                let cli_job = DispatchedJob {
                    job_id: JobId::const_new::<2>(),
                    scope,
                    transition,
                    input: EffectiveInput::new(cap_cli, Context::empty()),
                    deadline_epoch_ms: None,
                };
                let matches_syn = scope == ROOT_SCOPE_ID && transition == TransitionId::const_new::<1>();
                let matches_cli = scope == ROOT_SCOPE_ID && transition == TransitionId::const_new::<2>();

                if use_concurrent {
                    let mut port = ConcurrentCliWorkerPort::from_runner(
                        CliProviderConfig::agy(),
                        runner,
                        Vec::new(),
                    )
                    .with_task_router(router);
                    prop_assert_eq!(port.dispatch(syn_job), Ok(()));
                    drop(port.poll_report());
                    let syn_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(5);
                    let syn_rep = loop {
                        if let Some(rep) = port.poll_report() {
                            break rep;
                        }
                        prop_assert!(
                            std::time::Instant::now() < syn_deadline,
                            "timed out waiting for synthetic concurrent report"
                        );
                        std::thread::yield_now();
                    };
                    let expected_syn_outcome = if matches_syn {
                        GuardTag::const_new::<9>()
                    } else {
                        GuardTag::const_new::<1>()
                    };
                    let matched = matches!(
                        syn_rep,
                        WorkerReport::Succeeded { outcome, .. } if outcome == expected_syn_outcome
                    );
                    prop_assert!(matched);

                    prop_assert_eq!(port.dispatch(cli_job), Ok(()));
                    drop(port.poll_report());
                    let cli_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(5);
                    let _cli_rep = loop {
                        if let Some(rep) = port.poll_report() {
                            break rep;
                        }
                        prop_assert!(
                            std::time::Instant::now() < cli_deadline,
                            "timed out waiting for cli concurrent report"
                        );
                        std::thread::yield_now();
                    };
                    let recorded = port.spawner().runner().recorded();
                    let expected_calls = if matches_syn { 1 } else { 2 };
                    prop_assert_eq!(recorded.len(), expected_calls);
                    let last_dir = recorded.last().and_then(|s| s.working_dir.clone());
                    prop_assert_eq!(last_dir, matches_cli.then_some(worktree_dir));
                } else {
                    let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new())
                        .with_task_router(router);
                    prop_assert_eq!(port.dispatch(syn_job), Ok(()));
                    drop(port.poll_report());
                    let syn_rep = port.poll_report();
                    let expected_syn_outcome = if matches_syn {
                        GuardTag::const_new::<9>()
                    } else {
                        GuardTag::const_new::<1>()
                    };
                    let matched = matches!(
                        syn_rep,
                        Some(WorkerReport::Succeeded { outcome, .. }) if outcome == expected_syn_outcome
                    );
                    prop_assert!(matched);

                    prop_assert_eq!(port.dispatch(cli_job), Ok(()));
                    drop(port.poll_report());
                    drop(port.poll_report());
                    let recorded = port.runner().recorded();
                    let expected_calls = if matches_syn { 1 } else { 2 };
                    prop_assert_eq!(recorded.len(), expected_calls);
                    let last_dir = recorded.last().and_then(|s| s.working_dir.clone());
                    prop_assert_eq!(last_dir, matches_cli.then_some(worktree_dir));
                }
            }
        }

        #[test]
        fn both_ports_enforce_write_once_session_binding(
            sid_a_raw in 1u64..=10_000,
            sid_b_raw in 1u64..=10_000,
            digest_a in any::<u128>(),
            digest_b in any::<u128>(),
            use_concurrent in any::<bool>(),
        ) {
            if let (Some(sid_a), Some(sid_b)) = (
                symbiote_kernel::SessionId::try_from_u64(sid_a_raw),
                symbiote_kernel::SessionId::try_from_u64(sid_b_raw),
            ) {
                let b_a = symbiote_runtime::SessionBinding::new(
                    sid_a,
                    symbiote_runtime::SessionOriginDigest::from_u128(digest_a),
                );
                let b_b = symbiote_runtime::SessionBinding::new(
                    sid_b,
                    symbiote_runtime::SessionOriginDigest::from_u128(digest_b),
                );
                if use_concurrent {
                    let mut port = ConcurrentCliWorkerPort::from_runner(
                        CliProviderConfig::agy(),
                        FakeProcessRunner::new(),
                        Vec::new(),
                    );
                    prop_assert_eq!(port.session_binding(), None);
                    prop_assert_eq!(port.bind_session(b_a), Ok(()));
                    prop_assert_eq!(port.session_binding(), Some(b_a));
                    prop_assert_eq!(port.bind_session(b_a), Ok(()));
                    prop_assert_eq!(
                        port.bind_session(b_b),
                        if b_a == b_b {
                            Ok(())
                        } else {
                            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                        }
                    );
                    prop_assert_eq!(port.session_binding(), Some(b_a));
                } else {
                    let mut port = CliWorkerPort::new(
                        CliProviderConfig::agy(),
                        FakeProcessRunner::new(),
                        Vec::new(),
                    );
                    prop_assert_eq!(port.session_binding(), None);
                    prop_assert_eq!(port.bind_session(b_a), Ok(()));
                    prop_assert_eq!(port.session_binding(), Some(b_a));
                    prop_assert_eq!(port.bind_session(b_a), Ok(()));
                    prop_assert_eq!(
                        port.bind_session(b_b),
                        if b_a == b_b {
                            Ok(())
                        } else {
                            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                        }
                    );
                    prop_assert_eq!(port.session_binding(), Some(b_a));
                }
            }
        }

        #[test]
        fn sync_cli_port_always_retains_live_stop_handles_across_error_variants(err_kind in 0u8..10) {
            let (err, expected_reason) = prop_process_error(err_kind);
            let state = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
            let job_id = symbiote_kernel::JobId::const_new::<77>();
            let job = symbiote_runtime::DispatchedJob {
                job_id,
                scope: symbiote_kernel::ROOT_SCOPE_ID,
                transition: symbiote_petri::TransitionId::const_new::<1>(),
                input: symbiote_context::EffectiveInput::new(
                    symbiote_kernel::CapabilityId::const_new::<1>(),
                    symbiote_context::Context::default(),
                ),
                deadline_epoch_ms: None,
            };
            let mut port = CliWorkerPort::new(
                CliProviderConfig::agy(),
                PropStopHandleRunner { err, state: std::sync::Arc::clone(&state) },
                Vec::new(),
            );
            prop_assert_eq!(port.dispatch(job), Ok(()));
            prop_assert_eq!(
                port.poll_report(),
                Some(symbiote_runtime::WorkerReport::Started { job: job_id })
            );
            prop_assert_eq!(port.poll_report(), None);
            prop_assert_eq!(
                port.job_ownership(job_id),
                symbiote_runtime::WorkerJobOwnership::Owned
            );
            prop_assert_eq!(
                port.retention_state(),
                symbiote_runtime::WorkerRetentionState::RetainingWork
            );
            state.store(1, std::sync::atomic::Ordering::Release);
            prop_assert_eq!(port.poll_report(), None);
            state.store(2, std::sync::atomic::Ordering::Release);
            prop_assert_eq!(
                port.poll_report(),
                Some(symbiote_runtime::WorkerReport::Failed {
                    job: job_id,
                    reason: expected_reason,
                })
            );
            prop_assert_eq!(
                port.retention_state(),
                symbiote_runtime::WorkerRetentionState::Clean
            );
        }
    }
}

struct PropGatedHandle(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl crate::runner::SpawnedProcess for PropGatedHandle {
    fn try_wait(
        &mut self,
    ) -> Result<Option<crate::runner::ProcessOutput>, crate::runner::ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), crate::runner::ProcessError> {
        Err(crate::runner::ProcessError::IoFailed("EPERM".to_owned()))
    }

    fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
        match self.0.load(std::sync::atomic::Ordering::Acquire) {
            0 => crate::runner::ProcessStopStatus::StillRunning,
            1 => crate::runner::ProcessStopStatus::Inconclusive,
            _ => crate::runner::ProcessStopStatus::ConfirmedStopped(
                crate::runner::ConfirmedTermination::from_reaped_group(
                    crate::runner::ContainmentTier::ProcessGroupOnly,
                    crate::runner::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ),
            ),
        }
    }
}

fn prop_process_error(kind: u8) -> (crate::runner::ProcessError, symbiote_kernel::FailureKind) {
    match kind % 5 {
        0 => (
            crate::runner::ProcessError::IoFailed("pipe".to_owned()),
            symbiote_kernel::FailureKind::CapabilityError,
        ),
        1 => (
            crate::runner::ProcessError::TimedOut {
                timeout: crate::runner::CliTimeoutSecs::const_new::<2>(),
            },
            symbiote_kernel::FailureKind::TimedOut,
        ),
        2 => (
            crate::runner::ProcessError::SpawnFailed {
                program: "agy".to_owned(),
                detail: "fork failed".to_owned(),
            },
            symbiote_kernel::FailureKind::CapabilityError,
        ),
        3 => (
            crate::runner::ProcessError::NoScriptedResponse,
            symbiote_kernel::FailureKind::CapabilityError,
        ),
        _ => (
            crate::runner::ProcessError::UnconfirmedTermination("eperm".to_owned()),
            symbiote_kernel::FailureKind::CapabilityError,
        ),
    }
}

struct PropStopHandleRunner {
    err: crate::runner::ProcessError,
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl crate::runner::ProcessRunner for PropStopHandleRunner {
    fn run(
        &mut self,
        _spec: &crate::runner::CommandSpec,
    ) -> Result<crate::runner::ProcessOutput, crate::runner::ProcessError> {
        Err(self.err.clone())
    }

    fn run_with_stop_handle(
        &mut self,
        _spec: &crate::runner::CommandSpec,
        _timeout: Option<crate::runner::CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<crate::runner::ProcessOutput>, crate::runner::ProcessFailure> {
        Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
            self.err.clone(),
            crate::runner::BoxedSpawnedProcess::new(Box::new(PropGatedHandle(
                std::sync::Arc::clone(&self.state),
            ))),
        ))
    }
}

mod concurrent_cli_worker_port {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};

    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{
        DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    };

    use super::*;
    use crate::runner::{
        BoxedSpawnedProcess, CliTimeoutSecs, CommandSpec, ProcessError, ProcessFailure,
        ProcessSpawner,
    };

    struct PropStopHandleSpawner {
        err: ProcessError,
        state: Arc<AtomicU8>,
    }

    impl ProcessSpawner for PropStopHandleSpawner {
        type Handle = PropGatedHandle;

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Err(self.err.clone())
        }

        fn spawn_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, ProcessFailure> {
            Err(ProcessFailure::with_unconfirmed_stop(
                self.err.clone(),
                BoxedSpawnedProcess::new(Box::new(PropGatedHandle(Arc::clone(&self.state)))),
            ))
        }
    }

    proptest! {
        #[test]
        fn concurrent_cli_port_always_retains_live_stop_handles_across_error_variants(
            err_kind in 0u8..10,
        ) {
            let (err, expected_reason) = prop_process_error(err_kind);
            let state = Arc::new(AtomicU8::new(0));
            let job_id = JobId::const_new::<77>();
            let job = DispatchedJob {
                job_id,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::default()),
                deadline_epoch_ms: None,
            };
            let mut port = ConcurrentCliWorkerPort::new(
                CliProviderConfig::agy(),
                PropStopHandleSpawner { err, state: Arc::clone(&state) },
                Vec::new(),
            );
            prop_assert_eq!(port.dispatch(job), Ok(()));
            prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
            prop_assert_eq!(port.poll_report(), None);
            prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
            prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            state.store(1, Ordering::Release);
            prop_assert_eq!(port.poll_report(), None);
            state.store(2, Ordering::Release);
            prop_assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
            );
            prop_assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
        }
    }
}

mod producer_provenance_preflight {
    use symbiote_provider_contract::{MAX_PROMPT_BYTES, PromptText};
    use symbiote_runtime::ProducerProvenance;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn oversize_rendered_prompts_always_classify_as_synthetic_without_recording(
            extra_bytes in 1usize..=4096,
            use_codex in any::<bool>(),
        ) {
            let cap = CapabilityId::const_new::<1>();
            let cfg = if use_codex {
                CliProviderConfig::codex()
            } else {
                CliProviderConfig::agy()
            };
            let mut router = CapabilityTaskRouter::new();
            let Ok(instr) = PromptText::try_new("Check bounds.".to_owned()) else {
                return Err(TestCaseError::fail("valid instruction failed"));
            };
            prop_assert!(
                router
                    .insert(
                        TaskRouteKey::root(TransitionId::const_new::<1>(), cap),
                        TaskRoute::Cli(CliTaskRoute::with_instructions(instr)),
                    )
                    .is_ok()
            );
            let sync_port = CliWorkerPort::new(cfg.clone(), FakeProcessRunner::new(), Vec::new())
                .with_task_router(router.clone());
            let conc_port =
                ConcurrentCliWorkerPort::from_runner(cfg, FakeProcessRunner::new(), Vec::new())
                    .with_task_router(router);

            let huge = "x".repeat(MAX_PROMPT_BYTES + extra_bytes);
            let Ok(ctx) = Context::try_new(vec![huge]) else {
                return Err(TestCaseError::fail("oversize context failed"));
            };
            let job = DispatchedJob {
                job_id: JobId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(cap, ctx),
                deadline_epoch_ms: None,
            };
            prop_assert_eq!(sync_port.producer_provenance(&job), ProducerProvenance::Synthetic);
            prop_assert_eq!(conc_port.producer_provenance(&job), ProducerProvenance::Synthetic);
        }

        #[test]
        fn append_steering_guidance_is_identity_when_empty_and_preserves_order(
            base in "[a-zA-Z0-9 ]{1,32}",
            hints in prop::collection::vec("[a-zA-Z0-9]{1,16}", 0..4),
        ) {
            let parsed: Vec<symbiote_runtime::SteeringGuidance> = hints
                .iter()
                .filter_map(|h| symbiote_runtime::SteeringGuidance::try_new(h.clone()).ok())
                .collect();
            let rendered = crate::worker::append_steering_guidance(base.clone(), &parsed);
            if parsed.is_empty() {
                prop_assert_eq!(rendered, base);
            } else {
                prop_assert!(rendered.starts_with(&base));
                let mut cursor = base.len();
                for h in &parsed {
                    let found = rendered[cursor..].find(h.as_str());
                    prop_assert!(found.is_some());
                    if let Some(offset) = found {
                        cursor += offset + h.as_str().len();
                    }
                }
            }
        }
    }
}
