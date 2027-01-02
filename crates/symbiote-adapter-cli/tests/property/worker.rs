#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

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
        fn unconfirmed_stop_never_echoes_provider_text(
            code in 1i32..=128, secret in "[A-Za-z0-9]{1,64}",
        ) {
            use super::super::tests::concurrent_cli_worker_port::check_stop_error;
            use symbiote_adapter_cli::ProcessError;

            let system = std::io::Error::from_raw_os_error(code).to_string();
            check_stop_error(ProcessError::IoFailed(system.clone()), &system);
            let fixed = "live process group members remained after termination signal";
            check_stop_error(ProcessError::IoFailed(fixed.to_owned()), fixed);
            for suffix in ["", ")", " (os error x)", " (os error 1)"] {
                let raw = format!("TOKEN={secret}\n{suffix}");
                check_stop_error(ProcessError::IoFailed(raw), "process stop I/O failed");
            }
            check_stop_error(ProcessError::RunnerPanicked, "process runner panicked");
        }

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
        fn interruption_supplies_evidence_for_the_stopped_read_only_job(
            job in 1u64..=1000, retries in 0usize..=4,
        ) {
            super::super::tests::concurrent_cli_worker_port::check_interruption(
                JobId::try_from_u64(job).expect("job"), retries,
            );
        }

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

mod batch_c4_worker_contracts {
    use core::num::NonZeroU32;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use core::time::Duration;
    use std::collections::{BTreeMap, VecDeque};
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use symbiote_atlas::PatternId;
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_event_log::EventId as CancelEventId;
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, SessionId};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_provider_contract::{MAX_PROMPT_BYTES, PromptText};
    use symbiote_runtime::{
        CancelSignal, ClockPort, DispatchedJob, EpochMillis, JobDeadlineTarget, JobReportCursor,
        JobReportSeq, ManualClock, SessionBinding, SessionOriginDigest, TempIdPort, WorkerError,
        WorkerReport,
    };

    use super::*;
    use crate::answer_rule::AnswerRule;
    use crate::env_policy::ChildEnvPolicy;
    use crate::provider::{CliProviderConfig, CliProviderKind};
    use crate::routing::{
        CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
        UnroutedJobPolicy,
    };
    use crate::runner::{
        BoxedSpawnedProcess, CliTimeoutSecs, CommandSpec, ConfirmedTermination, ContainmentTier,
        FailedProcessExit, LivenessTimeoutSecs, NonZeroExitCode, PosixPid, ProcessError,
        ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner,
        ProcessStopStatus, SessionEscapeStatus, SpawnedProcess, WorkingDir,
    };
    use crate::worker::diagnostics::{
        CliFailureClass, CliFailureDiagnostic, CliFailureDiagnosticError, CliFailureSummary,
        CliFailureSummaryError, CompletedTelemetryCache, FailureDiagnosticCache,
        MAX_FAILURE_SUMMARY_BYTES, MAX_RETAINED_FAILURE_DIAGNOSTICS, WorkerProgressTelemetry,
        diagnostic_from_process_error, sanitize_single_line,
    };
    use crate::worker::prepare::{
        AnswerFormat, PreparedCliJob, PreparedPrompt, RenderedCliJob, effective_cli_timeout,
        prepare_cli_job, translate_cli_output,
    };
    use crate::worker::schema_temp::{
        CODEX_SCHEMA_DIR_PREFIX, CODEX_SCHEMA_FILE_NAME, CodexSchemaTempFile, SchemaSweepCursor,
        SchemaSweepStats, is_ascii_digits, is_hex_nonce, is_process_dead,
        parse_codex_schema_dir_pid, says_that_process_is_dead, sweep_stale_schema_dirs_with_cursor,
        sweep_stale_schema_entries, try_remove_stale_schema_dir,
    };

    struct PropTempId {
        dir: PathBuf,
        owner: NonZeroU32,
        seq: AtomicU64,
        fixed_seq: Option<u64>,
        nonce: u64,
    }

    impl PropTempId {
        fn new(dir: PathBuf) -> Self {
            Self {
                dir,
                owner: NonZeroU32::new(std::process::id()).unwrap_or(NonZeroU32::MIN),
                seq: AtomicU64::new(1),
                fixed_seq: None,
                nonce: 0x0123_4567_89ab_cdef,
            }
        }
    }

    impl TempIdPort for PropTempId {
        fn temp_dir(&self) -> PathBuf {
            self.dir.clone()
        }

        fn owner_id(&self) -> NonZeroU32 {
            self.owner
        }

        fn next_seq(&self) -> u64 {
            self.fixed_seq.unwrap_or_else(|| self.seq.fetch_add(1, Ordering::AcqRel))
        }

        fn next_nonce(&self, attempt: u64) -> u64 {
            if self.fixed_seq.is_some() { self.nonce } else { self.nonce.wrapping_add(attempt) }
        }
    }

    struct FailingWriter {
        fail_write: bool,
        fail_flush: bool,
    }

    impl io::Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_write { Err(io::Error::other("write-fail")) } else { Ok(buf.len()) }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush { Err(io::Error::other("flush-fail")) } else { Ok(()) }
        }
    }

    struct PropStopBox {
        statuses: VecDeque<ProcessStopStatus>,
    }

    impl SpawnedProcess for PropStopBox {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }

        fn poll_stop_status(&mut self) -> ProcessStopStatus {
            self.statuses.pop_front().unwrap_or(ProcessStopStatus::Inconclusive)
        }

        fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
            self.statuses.pop_front().unwrap_or(ProcessStopStatus::Inconclusive)
        }

        fn adopt_orphan_on_drop(&self) -> bool {
            false
        }
    }

    struct PropSyncRunner {
        max_to: Option<CliTimeoutSecs>,
        outcomes: VecDeque<Result<Option<ProcessOutput>, ProcessFailure>>,
        on_run: VecDeque<Box<dyn FnOnce() + Send>>,
    }

    impl PropSyncRunner {
        fn new(max_to: Option<CliTimeoutSecs>) -> Self {
            Self { max_to, outcomes: VecDeque::new(), on_run: VecDeque::new() }
        }
    }

    impl ProcessRunner for PropSyncRunner {
        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.max_to
        }

        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, r#"{"outcome":1,"context_delta":[]}"#, ""))
        }

        fn run_with_env_policy(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if let Some(cb) = self.on_run.pop_front() {
                cb();
            }
            self.outcomes.pop_front().unwrap_or_else(|| {
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    r#"{"outcome":1,"context_delta":[]}"#,
                    "",
                )))
            })
        }
    }

    struct PropConcHandleInner {
        try_waits: VecDeque<Result<Option<ProcessOutput>, ProcessError>>,
        kills: VecDeque<Result<(), ProcessError>>,
        poll_stops: VecDeque<ProcessStopStatus>,
        exhaust_stops: VecDeque<ProcessStopStatus>,
        observed_seq: VecDeque<u64>,
        retain_returns_back: bool,
        on_try_wait: VecDeque<Box<dyn FnOnce() + Send>>,
    }

    impl PropConcHandleInner {
        fn new() -> Self {
            Self {
                try_waits: VecDeque::new(),
                kills: VecDeque::new(),
                poll_stops: VecDeque::new(),
                exhaust_stops: VecDeque::new(),
                observed_seq: VecDeque::new(),
                retain_returns_back: false,
                on_try_wait: VecDeque::new(),
            }
        }
    }

    struct PropConcHandle(Arc<Mutex<PropConcHandleInner>>);

    impl PropConcHandle {
        fn new() -> (Self, Arc<Mutex<PropConcHandleInner>>) {
            let inner = Arc::new(Mutex::new(PropConcHandleInner::new()));
            (Self(Arc::clone(&inner)), inner)
        }
    }

    impl SpawnedProcess for PropConcHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cb) = g.on_try_wait.pop_front() {
                cb();
            }
            g.try_waits.pop_front().unwrap_or(Ok(None))
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .kills
                .pop_front()
                .unwrap_or(Ok(()))
        }

        fn poll_stop_status(&mut self) -> ProcessStopStatus {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .poll_stops
                .pop_front()
                .unwrap_or(ProcessStopStatus::Inconclusive)
        }

        fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .exhaust_stops
                .pop_front()
                .unwrap_or(ProcessStopStatus::Inconclusive)
        }

        fn retain_resource(
            &mut self,
            resource: Box<dyn core::any::Any + Send>,
        ) -> Option<Box<dyn core::any::Any + Send>> {
            if self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain_returns_back
            {
                Some(resource)
            } else {
                None
            }
        }

        fn adopt_orphan_on_drop(&self) -> bool {
            false
        }

        fn observed_output_bytes(&self) -> u64 {
            let mut g = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.observed_seq.pop_front().unwrap_or(0)
        }
    }

    struct PropConcSpawner {
        max_to: Option<CliTimeoutSecs>,
        spawns: VecDeque<Result<PropConcHandle, ProcessFailure>>,
    }

    impl PropConcSpawner {
        fn new(max_to: Option<CliTimeoutSecs>) -> Self {
            Self { max_to, spawns: VecDeque::new() }
        }
    }

    impl ProcessSpawner for PropConcSpawner {
        type Handle = PropConcHandle;

        fn max_timeout(&self) -> Option<CliTimeoutSecs> {
            self.max_to
        }

        fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            Ok(PropConcHandle::new().0)
        }

        fn spawn_with_env_policy(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
        ) -> Result<Self::Handle, ProcessFailure> {
            self.spawns.pop_front().unwrap_or_else(|| Ok(PropConcHandle::new().0))
        }
    }

    fn make_job(
        job_id: JobId,
        transition: TransitionId,
        deadline: Option<EpochMillis>,
    ) -> DispatchedJob<String> {
        DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition,
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: deadline,
        }
    }

    fn ok_answer(outcome: u16) -> ProcessOutput {
        ProcessOutput::new(
            ProcessExit::SUCCESS,
            format!(r#"{{"outcome":{outcome},"context_delta":[]}}"#),
            "",
        )
    }

    fn confirmed_witness() -> ConfirmedTermination {
        ConfirmedTermination::from_reaped_group(
            ContainmentTier::ProcessGroupOnly,
            SessionEscapeStatus::UnverifiedProcessGroupOnly,
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn diagnostics_prepare_and_schema_temp_enforce_all_worker_contracts(
            tag in "[a-z0-9]{1,8}",
            exit_code_raw in 1u8..=255,
            ctx_left in "[a-z0-9]{1,8}",
            ctx_right in "[a-z0-9]{1,8}",
            steer_left in "[a-z0-9]{1,8}",
            steer_right in "[a-z0-9]{1,8}",
        ) {
            // 1. worker/diagnostics.rs: all CliFailureClass, CliFailureSummary, CliFailureDiagnostic, sanitize_single_line,
            //    diagnostic_from_process_error, CompletedTelemetryCache & FailureDiagnosticCache!
            let all_classes = [
                CliFailureClass::UnroutedJob,
                CliFailureClass::PromptTooLarge,
                CliFailureClass::SpawnFailed,
                CliFailureClass::PollFailed,
                CliFailureClass::ProcessExit,
                CliFailureClass::ProviderError,
                CliFailureClass::EmptyOutput,
                CliFailureClass::MalformedOutput,
                CliFailureClass::MissingAssistantText,
                CliFailureClass::ValidationRejected,
                CliFailureClass::Cancelled,
                CliFailureClass::TimedOut,
                CliFailureClass::LivenessTimedOut,
            ];
            let failed_exit = FailedProcessExit::Exited(
                NonZeroExitCode::try_new(exit_code_raw).unwrap_or(NonZeroExitCode::const_new::<1>()),
            );
            let Ok(summary) = CliFailureSummary::try_new(format!("  err-{tag}  ")) else {
                return Err(TestCaseError::fail("valid summary must construct"));
            };
            prop_assert_eq!(summary.as_str(), format!("err-{tag}"));
            prop_assert_eq!(summary.as_inner().as_str(), format!("err-{tag}"));
            prop_assert_eq!(summary.as_ref(), format!("err-{tag}"));
            prop_assert_eq!(summary.to_string(), format!("err-{tag}"));
            prop_assert_eq!(CliFailureSummary::from_str(summary.as_str()), Ok(summary.clone()));
            prop_assert_eq!(CliFailureSummary::try_from(summary.as_str()), Ok(summary.clone()));
            prop_assert_eq!(CliFailureSummary::try_from(summary.clone().into_inner()), Ok(summary.clone()));
            prop_assert!(matches!(CliFailureSummary::try_new("   ".to_owned()), Err(CliFailureSummaryError::ByteLen { actual: 0 })), "empty rejected");
            prop_assert!(matches!(CliFailureSummary::try_new("x".repeat(MAX_FAILURE_SUMMARY_BYTES + 1)), Err(CliFailureSummaryError::ByteLen { .. })), "oversize rejected");
            prop_assert!(matches!(CliFailureSummary::try_new("a\nb".to_owned()), Err(CliFailureSummaryError::SingleLine(_))), "newline rejected");
            prop_assert!(matches!(CliFailureSummary::try_new("a\u{2028}b".to_owned()), Err(CliFailureSummaryError::SingleLine(_))), "line sep rejected");
            prop_assert!(matches!(CliFailureSummary::try_new("a\u{2029}b".to_owned()), Err(CliFailureSummaryError::SingleLine(_))), "para sep rejected");
            prop_assert_eq!(sanitize_single_line("  foo\n\tbar  baz ", 7), "foo bar");

            for class in all_classes {
                prop_assert!(!class.default_summary().is_empty());
                let _ = class.failure_kind();
                if class == CliFailureClass::ProcessExit {
                    prop_assert_eq!(
                        CliFailureDiagnostic::try_new(class, None, None),
                        Err(CliFailureDiagnosticError::MissingFailedProcessExit)
                    );
                    prop_assert_eq!(
                        CliFailureDiagnostic::try_new(class, Some(ProcessExit::SUCCESS), None),
                        Err(CliFailureDiagnosticError::SuccessfulProcessExit)
                    );
                    let diag = CliFailureDiagnostic::try_new(class, Some(failed_exit.into_process_exit()), Some(summary.clone()));
                    prop_assert!(diag.is_ok());
                    if let Ok(d) = diag {
                        prop_assert_eq!(d.class(), class);
                        prop_assert_eq!(d.failed_exit(), Some(failed_exit));
                        prop_assert_eq!(d.exit(), Some(failed_exit.into_process_exit()));
                        prop_assert_eq!(d.detail(), Some(&summary));
                        prop_assert_eq!(d.summary(), summary.as_str());
                    }
                } else {
                    prop_assert_eq!(
                        CliFailureDiagnostic::try_new(class, Some(ProcessExit::Signaled), None),
                        Err(CliFailureDiagnosticError::UnexpectedProcessExit(class))
                    );
                    let diag = CliFailureDiagnostic::try_new(class, None, None);
                    prop_assert!(diag.is_ok());
                    if let Ok(d) = diag {
                        prop_assert_eq!(d.class(), class);
                        prop_assert_eq!(d.failed_exit(), None);
                        prop_assert_eq!(d.exit(), None);
                        prop_assert_eq!(d.detail(), None);
                        prop_assert_eq!(d.summary(), class.default_summary());
                    }
                }
            }

            for err in [
                ProcessError::SpawnFailed { program: "p".to_owned(), detail: "d".to_owned() },
                ProcessError::TooManyOrphans,
                ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<5>() },
                ProcessError::RunnerPanicked,
                ProcessError::IncompleteOutput("inc".to_owned()),
                ProcessError::IoFailed("io".to_owned()),
                ProcessError::UnconfirmedTermination("u".to_owned()),
                ProcessError::NoScriptedResponse,
            ] {
                let _ = diagnostic_from_process_error(&err).reason();
            }

            // Caches: update existing & evict past MAX_RETAINED_FAILURE_DIAGNOSTICS!
            let mut tcache = CompletedTelemetryCache::new();
            let mut fcache = FailureDiagnosticCache::new();
            let j1 = JobId::const_new::<1>();
            let sample_tel = WorkerProgressTelemetry { job_id: j1, elapsed_ms: 1, bytes_observed: 2, idle_ms: 0 };
            prop_assert_eq!(tcache.get(j1), None);
            tcache.record(sample_tel);
            tcache.record(WorkerProgressTelemetry { elapsed_ms: 5, ..sample_tel });
            prop_assert_eq!(tcache.get(j1).map(|t| t.elapsed_ms), Some(5));
            let sample_diag = CliFailureDiagnostic::process_exit(failed_exit, None);
            fcache.record(j1, sample_diag.clone());
            fcache.record(j1, sample_diag.clone());
            for raw in 2u64..=(u64::try_from(MAX_RETAINED_FAILURE_DIAGNOSTICS).unwrap_or(256) + 5) {
                if let Some(jid) = JobId::try_from_u64(raw) {
                    tcache.record(WorkerProgressTelemetry { job_id: jid, elapsed_ms: raw, bytes_observed: 0, idle_ms: 0 });
                    fcache.record(jid, sample_diag.clone());
                }
            }
            prop_assert_eq!(tcache.get(j1), None);
            prop_assert_eq!(fcache.get(j1), None);

            // 2. worker/prepare.rs: translate_cli_output, prepare_cli_job, effective_cli_timeout!
            let t5 = CliTimeoutSecs::const_new::<5>();
            let t10 = CliTimeoutSecs::const_new::<10>();
            prop_assert_eq!(effective_cli_timeout(t10, Some(t5)), t5);
            prop_assert_eq!(effective_cli_timeout(t5, Some(t10)), t5);
            prop_assert_eq!(effective_cli_timeout(t5, None), t5);

            let fmt_agy_done = AnswerFormat { provider: CliProviderKind::Agy, mode: crate::CliExecutionMode::ReadOnly, rule: AnswerRule::DoneOrNotDone };
            let fmt_agy_any = AnswerFormat { provider: CliProviderKind::Agy, mode: crate::CliExecutionMode::ReadOnly, rule: AnswerRule::AnyOutcome };
            let out_failed = ProcessOutput::new(ProcessExit::Signaled, "", "");
            prop_assert_eq!(translate_cli_output(fmt_agy_any, j1, &out_failed).diagnostic.map(|d| d.class()), Some(CliFailureClass::ProcessExit));
            let out_empty = ProcessOutput::new(ProcessExit::SUCCESS, "   ", "");
            prop_assert_eq!(translate_cli_output(fmt_agy_any, j1, &out_empty).diagnostic.map(|d| d.class()), Some(CliFailureClass::EmptyOutput));
            let out_malformed = ProcessOutput::new(ProcessExit::SUCCESS, "{bad", "");
            prop_assert_eq!(translate_cli_output(fmt_agy_any, j1, &out_malformed).diagnostic.map(|d| d.class()), Some(CliFailureClass::MalformedOutput));
            let out_missing = ProcessOutput::new(ProcessExit::SUCCESS, r#"{"status":"SUCCESS"}"#, "");
            prop_assert_eq!(translate_cli_output(fmt_agy_any, j1, &out_missing).diagnostic.map(|d| d.class()), Some(CliFailureClass::MissingAssistantText));
            let out_prov_err = ProcessOutput::new(ProcessExit::SUCCESS, r#"{"status":"FAILED","error":"boom"}"#, "");
            prop_assert_eq!(translate_cli_output(fmt_agy_any, j1, &out_prov_err).diagnostic.map(|d| d.class()), Some(CliFailureClass::ProviderError));
            let out_invalid_json = ProcessOutput::new(ProcessExit::SUCCESS, "not-json", "");
            prop_assert_eq!(translate_cli_output(fmt_agy_any, j1, &out_invalid_json).diagnostic.map(|d| d.class()), Some(CliFailureClass::ValidationRejected));
            let out_zero_outcome = ProcessOutput::new(ProcessExit::SUCCESS, r#"{"outcome":0,"context_delta":[]}"#, "");
            prop_assert_eq!(translate_cli_output(fmt_agy_done, j1, &out_zero_outcome).diagnostic.map(|d| d.class()), Some(CliFailureClass::ValidationRejected));
            let out_not_done = ProcessOutput::new(ProcessExit::SUCCESS, r#"{"outcome":2,"context_delta":[]}"#, "");
            prop_assert_eq!(translate_cli_output(fmt_agy_done, j1, &out_not_done).report, WorkerReport::NotDone { job: j1 });
            prop_assert_eq!(translate_cli_output(fmt_agy_done, j1, &out_not_done).diagnostic.map(|d| d.class()), Some(CliFailureClass::ProviderError));
            let out_refused = ProcessOutput::new(ProcessExit::SUCCESS, r#"{"outcome":3,"context_delta":[]}"#, "");
            let done_refused = translate_cli_output(fmt_agy_done, j1, &out_refused);
            prop_assert!(done_refused.refused.is_some());
            prop_assert_eq!(done_refused.diagnostic.map(|d| d.class()), Some(CliFailureClass::ValidationRejected));

            // prepare_cli_job: Synthetic, Refused, Codex schema error, Agy with working_dir!
            let syn_out = SyntheticOutcome::new(GuardTag::const_new::<1>(), Context::empty());
            prop_assert!(matches!(
                prepare_cli_job(&CliProviderConfig::agy(), RenderedCliJob::Synthetic(syn_out.clone()), &mut || Err(io::Error::other("no"))),
                Ok(PreparedCliJob::Synthetic(_))
            ), "synthetic passes through");
            prop_assert!(prepare_cli_job(&CliProviderConfig::agy(), RenderedCliJob::Refused(sample_diag), &mut || Err(io::Error::other("no"))).is_err());
            if let Ok(p) = PromptText::try_new("do work".to_owned()) {
                let codex_schema_err = prepare_cli_job(
                    &CliProviderConfig::codex(),
                    RenderedCliJob::Prompt {
                        prepared: PreparedPrompt::Codex { prompt: p.clone(), working_dir: None },
                        instructions: None,
                        answer_rule: AnswerRule::AnyOutcome,
                    },
                    &mut || Err(io::Error::other("schema-err")),
                );
                prop_assert!(codex_schema_err.is_err());
                let wd = WorkingDir::try_new("/tmp".to_owned()).ok();
                let tid_dir = PropTempId::new(std::env::temp_dir());
                let codex_with_dir = prepare_cli_job(
                    &CliProviderConfig::codex(),
                    RenderedCliJob::Prompt {
                        prepared: PreparedPrompt::Codex {
                            prompt: p.clone(),
                            working_dir: wd.clone(),
                        },
                        instructions: None,
                        answer_rule: AnswerRule::AnyOutcome,
                    },
                    &mut || CodexSchemaTempFile::create_with_temp_id(&tid_dir),
                );
                prop_assert!(
                    matches!(codex_with_dir, Ok(PreparedCliJob::Command { .. })),
                    "codex prepares command with working_dir"
                );
                let mut agy_cfg = CliProviderConfig::agy();
                agy_cfg.working_dir = wd;
                if let Ok(spec) = crate::provider::build_command_spec(&agy_cfg, &p) {
                    let prep_agy = prepare_cli_job(
                        &agy_cfg,
                        RenderedCliJob::Prompt {
                            prepared: PreparedPrompt::Agy { prompt: p, spec },
                            instructions: None,
                            answer_rule: AnswerRule::AnyOutcome,
                        },
                        &mut || Err(io::Error::other("unused")),
                    );
                    prop_assert!(
                        matches!(prep_agy, Ok(PreparedCliJob::Command { .. })),
                        "agy prepares command with working_dir"
                    );
                }
            }
            let nul_ctx = Context::try_new(vec![format!("{ctx_left}\0{ctx_right}")])
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let nul_steer = symbiote_runtime::SteeringGuidance::try_new(format!(
                "{steer_left}\0{steer_right}"
            ))
            .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let nul_job = DispatchedJob {
                job_id: JobId::const_new::<9>(),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), nul_ctx),
                deadline_epoch_ms: None,
            };
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(
                r#"{"status":"SUCCESS","structured_output":{"outcome":1,"context_delta":[]}}"#,
            );
            let mut worker = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
            prop_assert_eq!(
                worker.dispatch_with_guidance(nul_job, core::slice::from_ref(&nul_steer)),
                Ok(())
            );
            prop_assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<9>() })
            );
            let done = worker.poll_report();
            prop_assert!(
                matches!(
                    done,
                    Some(WorkerReport::Succeeded { job, .. }) if job == JobId::const_new::<9>()
                ),
                "{done:?}"
            );
            let recorded = worker.runner().recorded();
            prop_assert_eq!(recorded.len(), 1);
            prop_assert!(recorded[0].args.iter().all(|arg| !arg.as_str().contains('\0')));
            let sent_prompt = recorded[0]
                .args
                .iter()
                .find_map(|arg| arg.as_str().strip_prefix("--print="))
                .ok_or_else(|| TestCaseError::fail("expected --print= argument"))?;
            let expected_ctx = format!("\"{ctx_left}\\u0000{ctx_right}\"");
            let expected_steer = format!("\"{steer_left}\\0{steer_right}\"");
            prop_assert!(sent_prompt.contains(&expected_ctx), "{sent_prompt}");
            prop_assert!(sent_prompt.contains(&expected_steer), "{sent_prompt}");
            // RenderedCliJob::first_ask for Synthetic -> None, and FirstAsk::again when prompt overflows MAX_PROMPT_BYTES -> None!
            prop_assert!(RenderedCliJob::Synthetic(syn_out).first_ask().is_none());
            if let Ok(max_p) = PromptText::try_new("a".repeat(MAX_PROMPT_BYTES)) {
                let r_max = RenderedCliJob::Prompt {
                    prepared: PreparedPrompt::Codex { prompt: max_p, working_dir: None },
                    instructions: None,
                    answer_rule: AnswerRule::DoneOrNotDone,
                };
                if let (Some(fa), Some(refused)) = (r_max.first_ask(), done_refused.refused.as_ref()) {
                    prop_assert!(fa.again(&CliProviderConfig::agy(), refused).is_none());
                }
            }
            if let Some(refused) = done_refused.refused.as_ref()
                && let Ok(probe_first) = PromptText::try_new("a".to_owned())
                && let Some(probe_corr) = refused.correct(&probe_first)
                && probe_corr.as_str().len() <= crate::MAX_AGY_PRINT_PROMPT_BYTES
            {
                let pad_len =
                    crate::MAX_AGY_PRINT_PROMPT_BYTES - (probe_corr.as_str().len() - 1) + 1;
                if let Ok(near_p) = PromptText::try_new("a".repeat(pad_len)) {
                    let r_near = RenderedCliJob::Prompt {
                        prepared: PreparedPrompt::Codex { prompt: near_p, working_dir: None },
                        instructions: None,
                        answer_rule: AnswerRule::DoneOrNotDone,
                    };
                    if let Some(fa) = r_near.first_ask() {
                        prop_assert!(fa.again(&CliProviderConfig::agy(), refused).is_none());
                    }
                }
            }

            // 3. worker/schema_temp.rs: parsers, process-dead check, sweep, cursor, and CodexSchemaTempFile hooks!
            prop_assert!(is_ascii_digits("12345") && !is_ascii_digits("") && !is_ascii_digits("12a"));
            prop_assert!(is_hex_nonce("0123456789abcdef") && !is_hex_nonce("short") && !is_hex_nonce("0123456789abcdeg"));
            prop_assert_eq!(parse_codex_schema_dir_pid("other-1-2"), None);
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}123")), None);
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}abc-1")), None);
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}0-1")), None);
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}42-1")).map(PosixPid::as_u32), Some(42));
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}42-0123456789abcdef-1")).map(PosixPid::as_u32), Some(42));
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}42-7-99")).map(PosixPid::as_u32), Some(42));
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}42-7-9-1")), None);
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}42-bad-1")), None);
            prop_assert_eq!(parse_codex_schema_dir_pid(&format!("{CODEX_SCHEMA_DIR_PREFIX}42-7-bad")), None);

            #[cfg(unix)]
            {
                let ans_ok = crate::runner::Answer { succeeded: true, text: String::new() };
                let ans_dead = crate::runner::Answer { succeeded: false, text: "No such process".to_owned() };
                let ans_eperm = crate::runner::Answer { succeeded: false, text: "Operation not permitted".to_owned() };
                prop_assert!(!says_that_process_is_dead(&ans_ok));
                prop_assert!(says_that_process_is_dead(&ans_dead));
                prop_assert!(!says_that_process_is_dead(&ans_eperm));
                if let Some(self_pid) = PosixPid::try_from_u32(std::process::id()) {
                    prop_assert_eq!(is_process_dead(self_pid).ok(), Some(false));
                }
                prop_assert_eq!(is_process_dead(PosixPid::MAX).ok(), Some(true));
            }

            let base = std::env::temp_dir().join(format!("sym-schema-prop-{}-{tag}", std::process::id()));
            drop(fs::remove_dir_all(&base));
            prop_assert!(fs::create_dir_all(&base).is_ok());

            // try_remove_stale_schema_dir: missing, file, symlink, dir with symlink schema, dir with regular schema!
            prop_assert!(!try_remove_stale_schema_dir(&base.join("missing")));
            let reg_file = base.join("reg");
            prop_assert!(fs::write(&reg_file, b"x").is_ok());
            prop_assert!(!try_remove_stale_schema_dir(&reg_file));
            #[cfg(unix)]
            {
                let sym_dir = base.join("sym");
                drop(std::os::unix::fs::symlink(&base, &sym_dir));
                prop_assert!(!try_remove_stale_schema_dir(&sym_dir));
                let dir_with_sym = base.join("dir_sym");
                prop_assert!(fs::create_dir_all(&dir_with_sym).is_ok());
                drop(std::os::unix::fs::symlink(&reg_file, dir_with_sym.join(CODEX_SCHEMA_FILE_NAME)));
                prop_assert!(!try_remove_stale_schema_dir(&dir_with_sym));
                drop(fs::remove_dir_all(&dir_with_sym));
            }
            let valid_stale = base.join(format!("{CODEX_SCHEMA_DIR_PREFIX}{}-1", PosixPid::MAX.as_u32()));
            prop_assert!(fs::create_dir_all(&valid_stale).is_ok());
            let schema_write_ok = fs::write(valid_stale.join(CODEX_SCHEMA_FILE_NAME), b"{}").is_ok();
            prop_assert!(schema_write_ok);
            prop_assert!(try_remove_stale_schema_dir(&valid_stale));
            // Directory containing a subdirectory named provider-response.schema.json (not a file!) -> removal fails cleanly!
            let dir_with_subdir = base.join("dir_with_subdir");
            prop_assert!(fs::create_dir_all(dir_with_subdir.join(CODEX_SCHEMA_FILE_NAME)).is_ok());
            prop_assert!(!try_remove_stale_schema_dir(&dir_with_subdir));
            drop(fs::remove_dir_all(&dir_with_subdir));

            // sweep_stale_schema_entries: Err, non-UTF-8, unparseable, current_pid, live pid (dead=false), dead with non-removable path, dead cached & uncached, is_dead Err, scan_budget!
            let stale_a = base.join(format!("{CODEX_SCHEMA_DIR_PREFIX}999999-1"));
            let stale_b = base.join(format!("{CODEX_SCHEMA_DIR_PREFIX}999999-2"));
            prop_assert!(fs::create_dir_all(&stale_a).is_ok());
            prop_assert!(fs::create_dir_all(&stale_b).is_ok());
            let mut items: Vec<io::Result<(OsString, PathBuf)>> = vec![
                Err(io::Error::other("ent")),
                Ok((OsString::from("ignore"), base.join("ignore"))),
                Ok((OsString::from(format!("{CODEX_SCHEMA_DIR_PREFIX}{}-1", std::process::id())), base.join("self"))),
                Ok((OsString::from(format!("{CODEX_SCHEMA_DIR_PREFIX}888888-1")), base.join("alive"))),
                Ok((OsString::from(format!("{CODEX_SCHEMA_DIR_PREFIX}999999-3")), base.join("missing-dead"))),
                Ok((OsString::from(format!("{CODEX_SCHEMA_DIR_PREFIX}999999-1")), stale_a)),
                Ok((OsString::from(format!("{CODEX_SCHEMA_DIR_PREFIX}999999-2")), stale_b)),
            ];
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt as _;
                items.insert(1, Ok((OsString::from_vec(vec![0xff]), base.join("bad"))));
            }
            let mut iter = items.into_iter();
            let mut cache = BTreeMap::new();
            let mut stats = SchemaSweepStats::default();
            prop_assert!(sweep_stale_schema_entries(&mut iter, std::process::id(), 100, &mut |pid| Ok(pid.as_u32() != 888_888), &mut cache, &mut stats));
            prop_assert_eq!(stats.removed, 2);

            // is_dead Err aborts sweep immediately (returns false); scan_budget == 0 returns false!
            let mut err_items = vec![Ok((OsString::from(format!("{CODEX_SCHEMA_DIR_PREFIX}999998-1")), base.join("x")))].into_iter();
            let mut stats_e = SchemaSweepStats::default();
            prop_assert!(!sweep_stale_schema_entries(&mut err_items, std::process::id(), 10, &mut |_| Err(io::Error::other("k")), &mut BTreeMap::new(), &mut stats_e));
            let mut budget_items = vec![Ok((OsString::from("a"), base.join("a")))].into_iter();
            prop_assert!(!sweep_stale_schema_entries(&mut budget_items, std::process::id(), 0, &mut |_| Ok(false), &mut BTreeMap::new(), &mut SchemaSweepStats::default()));

            // sweep_stale_schema_dirs_with_cursor: missing base, valid base, resume & base switch, poisoned cursor!
            let cursor = SchemaSweepCursor::new();
            prop_assert_eq!(sweep_stale_schema_dirs_with_cursor(&base.join("nope"), std::process::id(), &cursor).scanned, 0);
            let sub1 = base.join("sub1");
            let sub2 = base.join("sub2");
            prop_assert!(fs::create_dir_all(&sub1).is_ok() && fs::create_dir_all(&sub2).is_ok());
            // Create > 256 files in sub1 so first sweep does not hit EOF -> cursor stays populated -> base switch resets cursor!
            for idx in 0..260 {
                drop(fs::write(sub1.join(format!("f{idx}")), b""));
            }
            let s1 = sweep_stale_schema_dirs_with_cursor(&sub1, std::process::id(), &cursor);
            prop_assert_eq!(s1.scanned, 256);
            // Second sweep on same base resumes active cursor and hits EOF!
            let s1b = sweep_stale_schema_dirs_with_cursor(&sub1, std::process::id(), &cursor);
            prop_assert!(s1b.scanned > 0);
            // Populate cursor again then switch base to sub2!
            let _ = sweep_stale_schema_dirs_with_cursor(&sub1, std::process::id(), &cursor);
            let _ = sweep_stale_schema_dirs_with_cursor(&sub2, std::process::id(), &cursor);
            // Poison cursor mutex without panic! macro -> returns default stats!
            let cursor_arc = Arc::new(SchemaSweepCursor::new());
            let cursor_p = Arc::clone(&cursor_arc);
            let pt = std::thread::spawn(move || {
                if let Ok(_g) = cursor_p.state.lock() {
                    assert_eq!(0usize, 1usize);
                }
            });
            drop(pt.join());
            prop_assert_eq!(sweep_stale_schema_dirs_with_cursor(&sub2, std::process::id(), &cursor_arc).scanned, 0);

            // CodexSchemaTempFile::create_with_temp_id + create_in_with_hooks + write_exclusive_with_writer!
            let tid = PropTempId::new(base.clone());
            let tf = CodexSchemaTempFile::create_with_temp_id(&tid);
            prop_assert!(tf.is_ok());
            if let Ok(tf) = tf {
                let p_file = tf.file.clone();
                let p_dir = tf.dir.clone();
                prop_assert!(p_file.exists());
                prop_assert!(!tf.arg().as_str().is_empty());
                drop(tf);
                prop_assert!(!p_file.exists() && !p_dir.exists());
            }
            // AlreadyExists collision -> exhaustion, missing parent -> Err, canonicalize Err -> cleans up dir!
            let mut tid_fixed = PropTempId::new(base.clone());
            tid_fixed.fixed_seq = Some(77);
            let empty_json = "{}";
            let first_fixed = CodexSchemaTempFile::create_in_with_hooks(&base, empty_json, &tid_fixed, 2, &mut |p| fs::canonicalize(p));
            prop_assert!(first_fixed.is_ok());
            let dup_fixed = CodexSchemaTempFile::create_in_with_hooks(&base, empty_json, &tid_fixed, 2, &mut |p| fs::canonicalize(p));
            prop_assert!(dup_fixed.is_err());
            drop(first_fixed);
            let missing_parent = CodexSchemaTempFile::create_in_with_hooks(&base.join("no-parent"), empty_json, &tid, 2, &mut |p| fs::canonicalize(p));
            prop_assert!(missing_parent.is_err());
            let canon_err = CodexSchemaTempFile::create_in_with_hooks(&base, empty_json, &tid, 2, &mut |_| Err(io::Error::other("canon")));
            prop_assert!(canon_err.is_err());
            // write_exclusive_with_writer: non-UTF-8 path, open_writer Err, write_all Err, flush Err, invalid CliArg (huge path)!
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt as _;
                let non_utf8 = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));
                let non_utf8_res = CodexSchemaTempFile::write_exclusive_with_writer(base.clone(), non_utf8, empty_json, &mut |_| Err(io::Error::other("unused")));
                prop_assert!(non_utf8_res.is_err());
            }
            let wf = base.join("wtest.json");
            let open_err = CodexSchemaTempFile::write_exclusive_with_writer(base.clone(), wf.clone(), empty_json, &mut |_| Err(io::Error::other("open")));
            prop_assert!(open_err.is_err());
            let write_err = CodexSchemaTempFile::write_exclusive_with_writer(base.clone(), wf.clone(), empty_json, &mut |_| Ok(Box::new(FailingWriter { fail_write: true, fail_flush: false })));
            prop_assert!(write_err.is_err());
            let flush_err = CodexSchemaTempFile::write_exclusive_with_writer(base.clone(), wf.clone(), empty_json, &mut |_| Ok(Box::new(FailingWriter { fail_write: false, fail_flush: true })));
            prop_assert!(flush_err.is_err());
            let huge_name = PathBuf::from(format!("/{}", "a".repeat(20_000)));
            let huge_err = CodexSchemaTempFile::write_exclusive_with_writer(base.clone(), huge_name, empty_json, &mut |_| Ok(Box::new(FailingWriter { fail_write: false, fail_flush: false })));
            prop_assert!(huge_err.is_err());
            // write_exclusive error inside create_in_with_hooks (via canonicalize returning a directory that already has provider-response.schema.json)!
            let pre_dir = base.join("pre_existing_file_dir");
            prop_assert!(fs::create_dir_all(&pre_dir).is_ok());
            prop_assert!(fs::write(pre_dir.join(CODEX_SCHEMA_FILE_NAME), b"exists").is_ok());
            let pre_err = CodexSchemaTempFile::create_in_with_hooks(&base, empty_json, &tid, 2, &mut |d| {
                drop(fs::remove_dir(d));
                Ok(pre_dir.clone())
            });
            prop_assert!(pre_err.is_err());
            drop(fs::remove_dir_all(&base));
        }

        #[test]
        fn sync_and_concurrent_cli_worker_ports_enforce_all_lifecycle_cancel_and_retry_contracts(
            tag in "[a-z0-9]{1,6}",
        ) {
            let base = std::env::temp_dir().join(format!("sym-worker-prop-{}-{tag}", std::process::id()));
            drop(fs::remove_dir_all(&base));
            prop_assert!(fs::create_dir_all(&base).is_ok());

            let t1 = TransitionId::const_new::<1>();
            let t2 = TransitionId::const_new::<2>();
            let t3 = TransitionId::const_new::<3>();
            let t4 = TransitionId::const_new::<4>();
            let cap = CapabilityId::const_new::<1>();
            let mut router = CapabilityTaskRouter::new();
            drop(router.insert(
                TaskRouteKey::root(t2, cap),
                TaskRoute::Synthetic(SyntheticOutcome::new(GuardTag::const_new::<2>(), Context::empty())),
            ));
            let route_instr = PromptText::try_new("Stand ready.".to_owned()).ok();
            drop(router.insert(
                TaskRouteKey::root(t3, cap),
                TaskRoute::Cli(CliTaskRoute::new(route_instr, None).with_answer_rule(AnswerRule::DoneOrNotDone)),
            ));
            if let Ok(pat) = PatternId::try_new("pat_1".to_owned()) {
                drop(pat);
            }

            // === 1. CliWorkerPort (sync_port.rs + worker.rs) ===
            let sclock = Arc::new(ManualClock::new());
            let mut srunner = PropSyncRunner::new(Some(CliTimeoutSecs::const_new::<10>()));
            // Job 1: Ok(Some) normal success
            srunner.outcomes.push_back(Ok(Some(ok_answer(1))));
            // Job 2: synthetic (doesn't touch runner)
            // Job 3: DoneOrNotDone -> first refused (outcome 3), second accepted (outcome 1)!
            srunner.outcomes.push_back(Ok(Some(ok_answer(3))));
            srunner.outcomes.push_back(Ok(Some(ok_answer(1))));
            // Job 4: DoneOrNotDone -> first refused (outcome 3), clock advances past deadline -> second_run None -> TimedOut!
            srunner.outcomes.push_back(Ok(Some(ok_answer(3))));
            let sc_adv = Arc::clone(&sclock);
            srunner.on_run.push_back(Box::new(|| {}));
            srunner.on_run.push_back(Box::new(|| {}));
            srunner.on_run.push_back(Box::new(|| {}));
            srunner.on_run.push_back(Box::new(move || { let _ = sc_adv.advance(Duration::from_secs(20)); }));
            // Job 5: Ok(None) -> PollFailed
            srunner.outcomes.push_back(Ok(None));
            // Job 6: Err(Terminal) -> SpawnFailed
            srunner.outcomes.push_back(Err(ProcessFailure::from_error(ProcessError::SpawnFailed { program: "p".to_owned(), detail: "d".to_owned() })));
            // Job 7: Err(Unconfirmed) not expired -> held_failure_diagnostic -> poll_unconfirmed_stops (StillRunning -> Confirmed)!
            srunner.outcomes.push_back(Err(ProcessFailure::with_unconfirmed_stop(
                ProcessError::IoFailed("unconf-sync".to_owned()),
                BoxedSpawnedProcess::new(Box::new(PropStopBox {
                    statuses: VecDeque::from([
                        ProcessStopStatus::StillRunning,
                        ProcessStopStatus::ConfirmedStopped(confirmed_witness()),
                    ]),
                })),
            )));
            // Job 8: Err(Unconfirmed) expired -> diagnostic overridden to TimedOut!
            let sc_adv2 = Arc::clone(&sclock);
            srunner.on_run.push_back(Box::new(|| {}));
            srunner.on_run.push_back(Box::new(|| {}));
            srunner.on_run.push_back(Box::new(|| {}));
            srunner.on_run.push_back(Box::new(move || { let _ = sc_adv2.advance(Duration::from_secs(20)); }));
            srunner.outcomes.push_back(Err(ProcessFailure::with_unconfirmed_stop(
                ProcessError::IoFailed("unconf-expired".to_owned()),
                BoxedSpawnedProcess::new(Box::new(PropStopBox {
                    statuses: VecDeque::from([ProcessStopStatus::ConfirmedStopped(confirmed_witness())]),
                })),
            )));

            let mut sync_port = CliWorkerPort::with_clock_and_temp_id(
                CliProviderConfig::codex(),
                srunner,
                Arc::clone(&sclock),
                PropTempId::new(base.clone()),
                Vec::new(),
            ).with_task_router(router.clone());

            // Accessors & session/metadata methods!
            let _ = sync_port.clock();
            let _ = sync_port.temp_id();
            let _ = sync_port.config();
            let _ = sync_port.runner();
            let _ = sync_port.runner_mut();
            prop_assert!(sync_port.catalog_ids().is_empty());
            sync_port.set_catalog_ids(Vec::new());
            let _ = sync_port.task_router();
            let _ = sync_port.task_router_mut();
            prop_assert_eq!(sync_port.pending_count(), 0);
            prop_assert!(sync_port.current_epoch_millis().is_some());
            let dl_syn = sync_port.next_job_deadline(JobDeadlineTarget { scope: ROOT_SCOPE_ID, transition: t2, capability: cap });
            prop_assert_eq!(dl_syn, None);
            let dl_cli = sync_port.next_job_deadline(JobDeadlineTarget { scope: ROOT_SCOPE_ID, transition: t1, capability: cap });
            prop_assert!(dl_cli.is_some());
            let sb = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"prop-worker"),
            );
            prop_assert_eq!(sync_port.session_binding(), None);
            prop_assert!(sync_port.bind_session(sb).is_ok());
            prop_assert!(sync_port.verify_session_binding(sb).is_ok());
            prop_assert_eq!(sync_port.session_initial_context(), None);
            prop_assert!(sync_port.bind_session_with_context(sb, &Context::empty()).is_ok());
            prop_assert!(sync_port.verify_session_binding_with_context(sb, &Context::empty()).is_ok());
            sync_port.deliver_steering_guidance(JobId::const_new::<1>(), &[]);
            sync_port.restore_job_report_cursor(JobId::const_new::<1>(), JobReportCursor::Next(JobReportSeq::const_new::<1>()));
            // Empty poll_durable_report() returns None (covers sync_port.rs:360 ?) and valid producer_provenance returns Recorded (covers prepare.rs:240-250)!
            prop_assert_eq!(sync_port.poll_durable_report(), None);
            prop_assert!(matches!(
                sync_port.producer_provenance(&make_job(JobId::const_new::<1>(), t3, None)),
                symbiote_runtime::ProducerProvenance::Recorded(_)
            ), "valid routed job yields Recorded provenance");
            // Exercise UnconfirmedCliStop::poll_confirmed after drop_stopped (handle.as_mut()? == None)!
            {
                let mut ustop = crate::worker::UnconfirmedCliStop {
                    handle: crate::orphans::LastStop::new(Some(BoxedSpawnedProcess::new(Box::new(PropStopBox {
                        statuses: VecDeque::from([ProcessStopStatus::ConfirmedStopped(confirmed_witness())]),
                    })))),
                    reason: crate::worker::StopReason::TimedOut,
                    _schema_file: None,
                };
                prop_assert_eq!(ustop.poll_confirmed(), Some(crate::worker::StopReason::TimedOut));
                prop_assert_eq!(ustop.poll_confirmed(), None);
            }

            // Dispatch & run jobs 1..=8 plus cancelled (Requested & FenceRetired) plus pre-expired deadline & UnroutedFailClosed!
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let j4 = JobId::const_new::<4>();
            let j5 = JobId::const_new::<5>();
            let j6 = JobId::const_new::<6>();
            let j7 = JobId::const_new::<7>();
            let j8 = JobId::const_new::<8>();
            let j9 = JobId::const_new::<9>();
            let j10 = JobId::const_new::<10>();
            let j11 = JobId::const_new::<11>();

            prop_assert_eq!(sync_port.dispatch(make_job(j1, t1, None)), Ok(()));
            // Exercise durable / sequenced / unacknowledged / acknowledge latch paths on j1!
            prop_assert!(sync_port.poll_durable_report().is_some());
            prop_assert!(sync_port.poll_durable_report().is_some()); // redelivery
            prop_assert!(sync_port.poll_sequenced_report().is_some());
            prop_assert!(sync_port.unacknowledged_report().is_some());
            prop_assert!(sync_port.unacknowledged_report_seq().is_some());
            sync_port.acknowledge_report(j2); // non-matching job does not clear
            prop_assert!(sync_port.unacknowledged_report().is_some());
            // poll_report drains unacked!
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Started { .. })), "poll_report returns latched Started");
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })), "j1 succeeds");

            // Job 2 (synthetic) + Job 3 (DoneOrNotDone second ask succeeds) + Job 4 (second ask times out)!
            prop_assert_eq!(sync_port.dispatch(make_job(j2, t2, None)), Ok(()));
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Started { .. })), "j2 started");
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })), "j2 synthetic succeeds");

            prop_assert_eq!(sync_port.dispatch(make_job(j3, t3, None)), Ok(()));
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Started { .. })), "j3 started");
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })), "j3 second ask succeeds");

            let d4 = sclock.now_epoch_millis().saturating_add_millis(5_000);
            prop_assert_eq!(sync_port.dispatch(make_job(j4, t3, Some(d4))), Ok(()));
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Started { .. })), "j4 started");
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::TimedOut, .. })), "j4 second ask times out");
            prop_assert_eq!(sync_port.failure_diagnostic(j4).map(CliFailureDiagnostic::class), Some(CliFailureClass::TimedOut));

            // Job 5 (Ok(None)), Job 6 (Terminal), Job 7 (Unconfirmed not expired), Job 8 (Unconfirmed expired)!
            for (jid, expected_class) in [(j5, CliFailureClass::PollFailed), (j6, CliFailureClass::SpawnFailed)] {
                prop_assert_eq!(sync_port.dispatch(make_job(jid, t1, None)), Ok(()));
                drop(sync_port.poll_report()); // Started
                prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { .. })), "j5/j6 fail");
                prop_assert_eq!(sync_port.failure_diagnostic(jid).map(CliFailureDiagnostic::class), Some(expected_class));
            }

            prop_assert_eq!(sync_port.dispatch(make_job(j7, t1, None)), Ok(()));
            drop(sync_port.poll_report()); // Started
            prop_assert_eq!(sync_port.poll_report(), None); // unconfirmed stop held
            prop_assert_eq!(sync_port.held_failure_diagnostic(j7).map(|d| d.class()), Some(CliFailureClass::PollFailed));
            sync_port.send_cancel(j7, CancelSignal::FenceRetired);
            prop_assert_eq!(sync_port.poll_report(), None); // StillRunning
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { .. })), "j7 confirmed failed");

            let d8 = sclock.now_epoch_millis().saturating_add_millis(5_000);
            prop_assert_eq!(sync_port.dispatch(make_job(j8, t1, Some(d8))), Ok(()));
            drop(sync_port.poll_report()); // Started
            prop_assert_eq!(sync_port.poll_report(), None); // unconfirmed stop expired -> TimedOut
            prop_assert_eq!(sync_port.held_failure_diagnostic(j8).map(|d| d.class()), Some(CliFailureClass::TimedOut));
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::TimedOut, .. })), "j8 confirmed TimedOut");

            let (Ok(ev1), Ok(ev2), Ok(ev3), Ok(ev4), Ok(ev5)) = (
                CancelEventId::try_new(1, 1),
                CancelEventId::try_new(1, 2),
                CancelEventId::try_new(1, 3),
                CancelEventId::try_new(1, 4),
                CancelEventId::try_new(1, 5),
            ) else {
                return Err(TestCaseError::fail("valid EventIds must construct"));
            };
            // Job 9 (cancelled Requested), Job 10 (cancelled FenceRetired), Job 11 (already expired deadline)!
            prop_assert_eq!(sync_port.dispatch(make_job(j9, t1, None)), Ok(()));
            // Check job_ownership for an absent job while j9 is pending so held_jobs iterates through self.pending!
            prop_assert_ne!(sync_port.job_ownership(j10), WorkerJobOwnership::Owned);
            prop_assert_eq!(sync_port.job_ownership(j9), WorkerJobOwnership::Owned);
            sync_port.send_cancel(j10, CancelSignal::FenceRetired);
            sync_port.send_cancel(j9, CancelSignal::Requested(ev1));
            sync_port.send_cancel(j9, CancelSignal::FenceRetired);
            drop(sync_port.poll_report()); // Started
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::CancelAcknowledged { .. })), "j9 cancel ack");
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::Cancelled, .. })), "j9 cancelled");

            prop_assert_eq!(sync_port.dispatch(make_job(j10, t1, None)), Ok(()));
            sync_port.send_cancel(j10, CancelSignal::FenceRetired);
            drop(sync_port.poll_report()); // Started
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::Cancelled, .. })), "j10 fence retired");

            // Synthetic work has no CLI execution mode and supplies no evidence.
            let job = JobId::const_new::<90>();
            prop_assert_eq!(sync_port.dispatch(make_job(job, t2, None)), Ok(()));
            sync_port.send_cancel(job, CancelSignal::Interrupted);
            prop_assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job }));
            prop_assert_eq!(sync_port.poll_report(), Some(WorkerReport::InDoubt { job }));
            prop_assert_eq!(sync_port.poll_report(), None);

            prop_assert_eq!(sync_port.dispatch(make_job(j11, t1, Some(EpochMillis::from_millis(0)))), Ok(()));
            drop(sync_port.poll_report()); // Started
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::TimedOut, .. })), "j11 pre-expired");

            // UnroutedFailClosed & second ask returning Unconfirmed (covers sync_port.rs:190 ?) & with_clock & into_ordered!
            let fc_router = CapabilityTaskRouter::new().with_unrouted_policy(UnroutedJobPolicy::FailClosed);
            let mut fc_sync = CliWorkerPort::with_clock(
                CliProviderConfig::agy(),
                PropSyncRunner::new(None),
                Arc::clone(&sclock),
                Vec::new(),
            ).with_task_router(fc_router.clone());
            prop_assert_eq!(fc_sync.dispatch(make_job(j1, t4, None)), Ok(()));
            drop(fc_sync.poll_report());
            prop_assert!(matches!(fc_sync.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })), "unrouted fail closed");
            // Second ask in sync_port returning Unconfirmed!
            sync_port.runner_mut().outcomes.push_back(Ok(Some(ok_answer(3))));
            sync_port.runner_mut().outcomes.push_back(Err(ProcessFailure::with_unconfirmed_stop(
                ProcessError::IoFailed("second-unconf".to_owned()),
                BoxedSpawnedProcess::new(Box::new(PropStopBox {
                    statuses: VecDeque::from([ProcessStopStatus::ConfirmedStopped(confirmed_witness())]),
                })),
            )));
            prop_assert_eq!(sync_port.dispatch(make_job(j11, t3, None)), Ok(()));
            drop(sync_port.poll_report()); // Started
            prop_assert_eq!(sync_port.poll_report(), None); // second ask unconfirmed!
            prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { .. })), "second ask unconfirmed resolves");
            // Oversize prompt on sync_port exercises prepare_cli_job Err(diag) on the main PropSyncRunner+PropTempId instantiation!
            if let Ok(huge_ctx) = Context::try_new(vec!["x".repeat(MAX_PROMPT_BYTES + 16)]) {
                let huge_job = DispatchedJob {
                    job_id: j11,
                    scope: ROOT_SCOPE_ID,
                    transition: t1,
                    input: EffectiveInput::new(cap, huge_ctx),
                    deadline_epoch_ms: None,
                };
                prop_assert_eq!(sync_port.dispatch(huge_job), Ok(()));
                drop(sync_port.poll_report()); // Started
                prop_assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })), "oversize prompt fails prepare");
            }
            drop(sync_port.into_ordered());

            // === 2. ConcurrentCliWorkerPort (concurrent_port.rs + live_process.rs) ===
            let cclock = Arc::new(ManualClock::new());
            let cspawner = PropConcSpawner::new(Some(CliTimeoutSecs::const_new::<10>()));
            let mut cfg_conc = CliProviderConfig::codex();
            cfg_conc.liveness_timeout_secs = Some(LivenessTimeoutSecs::const_new::<2>());

            let mut conc_port = ConcurrentCliWorkerPort::with_clock_and_temp_id(
                cfg_conc.clone(),
                cspawner,
                Arc::clone(&cclock),
                PropTempId::new(base.clone()),
                Vec::new(),
            ).with_task_router(router);

            // Accessors + session + metadata + constructors!
            let _ = conc_port.clock();
            let _ = conc_port.temp_id();
            let _ = conc_port.config();
            let _ = conc_port.spawner();
            let _ = conc_port.catalog_ids();
            conc_port.set_catalog_ids(Vec::new());
            let _ = conc_port.task_router();
            let _ = conc_port.task_router_mut();
            prop_assert_eq!(conc_port.in_flight_count(), 0);
            prop_assert!(!conc_port.record_job_heartbeat(j1));
            prop_assert!(conc_port.current_epoch_millis().is_some());
            let cdl_syn = conc_port.next_job_deadline(JobDeadlineTarget { scope: ROOT_SCOPE_ID, transition: t2, capability: cap });
            prop_assert_eq!(cdl_syn, None);
            let cdl_cli = conc_port.next_job_deadline(JobDeadlineTarget { scope: ROOT_SCOPE_ID, transition: t1, capability: cap });
            prop_assert!(cdl_cli.is_some());
            prop_assert_eq!(conc_port.session_binding(), None);
            prop_assert!(conc_port.bind_session(sb).is_ok());
            prop_assert!(conc_port.verify_session_binding(sb).is_ok());
            prop_assert_eq!(conc_port.session_initial_context(), None);
            prop_assert!(conc_port.bind_session_with_context(sb, &Context::empty()).is_ok());
            prop_assert!(conc_port.verify_session_binding_with_context(sb, &Context::empty()).is_ok());
            conc_port.deliver_steering_guidance(j1, &[]);
            conc_port.restore_job_report_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<1>()));
            drop(ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), PropConcSpawner::new(None), Vec::new()).into_ordered());
            drop(ConcurrentCliWorkerPort::with_clock(CliProviderConfig::agy(), PropConcSpawner::new(None), Arc::clone(&cclock), Vec::new()));

            // Case A: Synthetic job + send_cancel on synthetic + synthetic poll!
            prop_assert_eq!(conc_port.dispatch(make_job(j1, t2, None)), Ok(()));
            prop_assert_eq!(conc_port.dispatch(make_job(j1, t2, None)), Err(WorkerError::DispatchRejected(format!("job {j1} is already in flight"))));
            prop_assert!(conc_port.active_job_telemetry().is_empty());
            prop_assert_eq!(conc_port.held_failure_diagnostic(j1), None);
            conc_port.send_cancel(j1, CancelSignal::FenceRetired);
            prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Started { .. })), "syn started");
            prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::Cancelled, .. })), "syn cancelled");

            prop_assert_eq!(conc_port.dispatch(make_job(j2, t2, None)), Ok(()));
            drop(conc_port.poll_report()); // Started
            prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Succeeded { .. })), "syn succeeds");

            // Case B: Running process with heartbeat, observed_output_bytes growth, liveness timeout (kill Ok & kill Err -> Stopping -> UnconfirmedStop -> ConfirmedWithOutput / ConfirmedStopped)!
            {
                let (h, hi) = PropConcHandle::new();
                {
                    let mut g = hi.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.retain_returns_back = true;
                    g.try_waits.push_back(Ok(None)); // observed=10 -> updates activity
                    g.try_waits.push_back(Ok(None)); // idle >= 2s -> liveness timeout, kill Ok!
                    g.observed_seq.push_back(10);
                    g.observed_seq.push_back(10);
                    g.kills.push_back(Ok(()));
                }
                conc_port.spawner_mut().spawns.push_back(Ok(h));
                prop_assert_eq!(conc_port.dispatch(make_job(j3, t1, None)), Ok(()));
                // Latch methods on conc_port (including poll_report draining unacked latch!) + held_failure_diagnostic on Running!
                prop_assert!(conc_port.poll_durable_report().is_some());
                prop_assert!(conc_port.poll_durable_report().is_some());
                prop_assert!(conc_port.poll_sequenced_report().is_some());
                prop_assert!(conc_port.unacknowledged_report().is_some());
                prop_assert!(conc_port.unacknowledged_report_seq().is_some());
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Started { .. })), "poll_report drains latched Started");
                prop_assert_eq!(conc_port.held_failure_diagnostic(j3), None);
                prop_assert!(conc_port.record_job_heartbeat(j3));
                prop_assert_eq!(conc_port.active_job_telemetry().len(), 1);
                prop_assert_eq!(conc_port.poll_report(), None); // bytes observed grew
                let _ = cclock.advance(Duration::from_secs(3));
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::TimedOut, .. })), "liveness timeout");
                prop_assert_eq!(conc_port.failure_diagnostic(j3).map(CliFailureDiagnostic::class), Some(CliFailureClass::LivenessTimedOut));
                prop_assert!(conc_port.completed_job_telemetry(j3).is_some());
            }

            // Case C: Liveness timeout with kill Err -> Stopping -> send_cancel ignored during Stopping(Liveness) -> poll_stopping retries -> UnconfirmedStop -> ConfirmedStopped!
            {
                let (h, hi) = PropConcHandle::new();
                {
                    let mut g = hi.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.try_waits.push_back(Ok(None));
                    g.observed_seq.push_back(0);
                    for _ in 0..=(crate::worker::MAX_STOPPING_KILL_ATTEMPTS + 2) {
                        g.kills.push_back(Err(ProcessError::IoFailed("kfail".to_owned())));
                        g.poll_stops.push_back(ProcessStopStatus::StillRunning);
                    }
                    g.exhaust_stops.push_back(ProcessStopStatus::Inconclusive);
                    g.exhaust_stops.push_back(ProcessStopStatus::ConfirmedStopped(confirmed_witness()));
                }
                conc_port.spawner_mut().spawns.push_back(Ok(h));
                prop_assert_eq!(conc_port.dispatch(make_job(j4, t1, None)), Ok(()));
                drop(conc_port.poll_report()); // Started
                let _ = cclock.advance(Duration::from_secs(3));
                prop_assert_eq!(conc_port.poll_report(), None); // enters Stopping(LivenessTimedOut)
                prop_assert!(!conc_port.record_job_heartbeat(j4)); // not Running
                prop_assert_eq!(conc_port.held_failure_diagnostic(j4).map(|d| d.class()), Some(CliFailureClass::LivenessTimedOut));
                conc_port.send_cancel(j4, CancelSignal::Interrupted);
                conc_port.send_cancel(j4, CancelSignal::FenceRetired); // ignored in Stopping(Liveness)
                for _ in 0..crate::worker::MAX_STOPPING_KILL_ATTEMPTS {
                    prop_assert_eq!(conc_port.poll_report(), None);
                }
                // Now in UnconfirmedStop: first exhaust poll is Inconclusive, second is ConfirmedStopped!
                prop_assert_eq!(conc_port.held_failure_diagnostic(j4).map(|d| d.class()), Some(CliFailureClass::LivenessTimedOut));
                conc_port.send_cancel(j4, CancelSignal::Interrupted);
                conc_port.send_cancel(j4, CancelSignal::FenceRetired); // merge_cancel on LivenessTimedOut in UnconfirmedStop is no-op
                prop_assert_eq!(conc_port.poll_report(), None);
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::TimedOut, .. })), "unconfirmed liveness finally confirmed");
            }

            // Case D: Deadline expired while Running (kill Ok AND kill Err -> Stopping(TimedOut) -> poll_stopping ConfirmedWithOutput)!
            {
                let (h1, hi1) = PropConcHandle::new();
                hi1.lock().unwrap_or_else(std::sync::PoisonError::into_inner).kills.push_back(Ok(()));
                conc_port.spawner_mut().spawns.push_back(Ok(h1));
                prop_assert_eq!(conc_port.dispatch(make_job(j5, t1, None)), Ok(()));
                drop(conc_port.poll_report());
                let _ = cclock.advance(Duration::from_secs(15));
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::TimedOut, .. })), "deadline kill Ok");

                let (h2, hi2) = PropConcHandle::new();
                {
                    let mut g = hi2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.kills.push_back(Err(ProcessError::IoFailed("k1".to_owned())));
                    g.kills.push_back(Err(ProcessError::IoFailed("k2".to_owned())));
                    g.poll_stops.push_back(ProcessStopStatus::ConfirmedWithOutput { output: ok_answer(1), termination: confirmed_witness() });
                }
                conc_port.spawner_mut().spawns.push_back(Ok(h2));
                prop_assert_eq!(conc_port.dispatch(make_job(j6, t1, None)), Ok(()));
                drop(conc_port.poll_report());
                let _ = cclock.advance(Duration::from_secs(15));
                prop_assert_eq!(conc_port.poll_report(), None); // enters Stopping(TimedOut)
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::TimedOut, .. })), "stopping ConfirmedWithOutput on TimedOut stays TimedOut");
            }

            // Case E: poll_running try_wait Err (TimedOut & IoFailed, with kill Ok & kill Err -> poll_stopping kill Ok & ConfirmedStopped)!
            for err_case in 0u8..4 {
                let (h, hi) = PropConcHandle::new();
                {
                    let mut g = hi.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    match err_case {
                        0 => {
                            g.try_waits.push_back(Err(ProcessError::IoFailed("io".to_owned())));
                            g.kills.push_back(Ok(()));
                        }
                        1 => {
                            g.try_waits.push_back(Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<5>() }));
                            g.kills.push_back(Err(ProcessError::IoFailed("k".to_owned())));
                            g.kills.push_back(Ok(())); // poll_stopping kill_and_take_output Ok!
                            g.poll_stops.push_back(ProcessStopStatus::ConfirmedStopped(confirmed_witness()));
                        }
                        2 => {
                            g.try_waits.push_back(Err(ProcessError::IoFailed("io2".to_owned())));
                            g.kills.push_back(Err(ProcessError::IoFailed("k".to_owned())));
                            g.kills.push_back(Err(ProcessError::IoFailed("k2".to_owned())));
                            g.poll_stops.push_back(ProcessStopStatus::ConfirmedStopped(confirmed_witness()));
                        }
                        _ => {
                            // try_wait Ok(Some) where deadline expires during try_wait -> TimedOut!
                            let cc_cb = Arc::clone(&cclock);
                            g.on_try_wait.push_back(Box::new(move || { let _ = cc_cb.advance(Duration::from_secs(20)); }));
                            g.try_waits.push_back(Ok(Some(ok_answer(1))));
                        }
                    }
                }
                conc_port.spawner_mut().spawns.push_back(Ok(h));
                prop_assert_eq!(conc_port.dispatch(make_job(j7, t1, None)), Ok(()));
                drop(conc_port.poll_report()); // Started
                let first = conc_port.poll_report();
                if err_case == 1 || err_case == 2 {
                    prop_assert_eq!(first, None);
                    prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { .. })), "stopping poll resolves");
                } else {
                    prop_assert!(matches!(first, Some(WorkerReport::Failed { .. })), "immediate failure");
                }
            }

            // Case F: send_cancel on Running (kill Ok with & without output; kill Err -> Stopping(Cancelled) -> repeated send_cancel merging & exhausting to UnconfirmedStop -> poll_unconfirmed_stop ConfirmedWithOutput)!
            {
                conc_port.send_cancel(JobId::const_new::<999>(), CancelSignal::FenceRetired); // unknown job

                // Keep a valid answer at interruption. A refusal must not start a second ask.
                for (job, outcome) in [(JobId::const_new::<91>(), 3), (JobId::const_new::<92>(), 1)] {
                    let (handle, state) = PropConcHandle::new();
                    state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                        .poll_stops.push_back(ProcessStopStatus::ConfirmedWithOutput {
                            output: ok_answer(outcome), termination: confirmed_witness(),
                        });
                    conc_port.spawner_mut().spawns.push_back(Ok(handle));
                    prop_assert_eq!(conc_port.dispatch(make_job(job, t3, None)), Ok(()));
                    conc_port.send_cancel(job, CancelSignal::Interrupted);
                    prop_assert_eq!(conc_port.poll_report(), Some(WorkerReport::Started { job }));
                    if outcome == 1 {
                        prop_assert_eq!(conc_port.poll_report(), Some(WorkerReport::Succeeded {
                            job, outcome: GuardTag::const_new::<1>(), context_delta: vec![], expansion: None,
                        }));
                    } else {
                        prop_assert_eq!(conc_port.poll_report(), Some(WorkerReport::InDoubt { job }));
                        prop_assert_eq!(conc_port.poll_report(), Some(WorkerReport::RetryEvidence {
                            job,
                            evidence: symbiote_kernel::RetrySafetyEvidence::typed_semantics(symbiote_kernel::RetryWitnessId::from(job)),
                        }));
                    }
                    prop_assert_eq!(conc_port.poll_report(), None);
                }
                // Running -> send_cancel kill Ok returning output (not expired) -> Succeeded!
                let (h_ok, hi_ok) = PropConcHandle::new();
                {
                    let mut g = hi_ok.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.kills.push_back(Ok(()));
                    g.poll_stops.push_back(ProcessStopStatus::ConfirmedWithOutput { output: ok_answer(1), termination: confirmed_witness() });
                }
                conc_port.spawner_mut().spawns.push_back(Ok(h_ok));
                prop_assert_eq!(conc_port.dispatch(make_job(j8, t1, None)), Ok(()));
                conc_port.send_cancel(j8, CancelSignal::Requested(ev2));
                drop(conc_port.poll_report()); // Started
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Succeeded { .. })), "cancel after already finished preserves output");

                // Running -> send_cancel kill Ok with no output -> CancelAcknowledged + Failed(Cancelled)!
                let (h_no, hi_no) = PropConcHandle::new();
                {
                    let mut g = hi_no.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.kills.push_back(Ok(()));
                    g.poll_stops.push_back(ProcessStopStatus::ConfirmedStopped(confirmed_witness()));
                }
                conc_port.spawner_mut().spawns.push_back(Ok(h_no));
                prop_assert_eq!(conc_port.dispatch(make_job(j8, t1, None)), Ok(()));
                conc_port.send_cancel(j8, CancelSignal::Requested(ev3));
                drop(conc_port.poll_report()); // Started
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::CancelAcknowledged { .. })), "cancel ack");
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::Cancelled, .. })), "cancel failed");

                // Running -> send_cancel kill Err -> Stopping(Cancelled) -> send_cancel kill Ok!
                let (h_s2, hi_s2) = PropConcHandle::new();
                {
                    let mut g = hi_s2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.kills.push_back(Err(ProcessError::IoFailed("k1".to_owned())));
                    g.kills.push_back(Ok(()));
                    g.poll_stops.push_back(ProcessStopStatus::ConfirmedStopped(confirmed_witness()));
                }
                conc_port.spawner_mut().spawns.push_back(Ok(h_s2));
                prop_assert_eq!(conc_port.dispatch(make_job(j8, t1, None)), Ok(()));
                conc_port.send_cancel(j8, CancelSignal::FenceRetired);
                conc_port.send_cancel(j8, CancelSignal::Requested(ev4));
                drop(conc_port.poll_report()); // Started
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::CancelAcknowledged { .. })), "merged cancel ack");
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::Cancelled, .. })), "merged cancel failed");

                // Running -> send_cancel kill Err x (MAX+1) -> exhausts via send_cancel into UnconfirmedStop -> merge_cancel -> poll_unconfirmed_stop ConfirmedWithOutput!
                let (h_ex, hi_ex) = PropConcHandle::new();
                {
                    let mut g = hi_ex.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    for _ in 0..=(crate::worker::MAX_STOPPING_KILL_ATTEMPTS + 2) {
                        g.kills.push_back(Err(ProcessError::IoFailed("k".to_owned())));
                    }
                    g.exhaust_stops.push_back(ProcessStopStatus::ConfirmedWithOutput { output: ok_answer(3), termination: confirmed_witness() });
                }
                conc_port.spawner_mut().spawns.push_back(Ok(h_ex));
                prop_assert_eq!(conc_port.dispatch(make_job(j8, t3, None)), Ok(()));
                drop(conc_port.poll_report()); // Started
                for _ in 0..=crate::worker::MAX_STOPPING_KILL_ATTEMPTS {
                    conc_port.send_cancel(j8, CancelSignal::FenceRetired);
                }
                conc_port.send_cancel(j8, CancelSignal::Requested(ev5));
                // poll_unconfirmed_stop returns refused output (outcome 3), and into_second_ask sees non-Running -> None -> ValidationRejected!
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })), "non-running refused skips second ask");
            }

            // Case G: DoneOrNotDone second ask in ConcurrentCliWorkerPort (refused twice -> first_ask None; UnconfirmedInitStop on second ask; start failure; UnroutedFailClosed prepare Err; spawn Terminal Err; UnconfirmedInitStop)!
            {
                let (h1, hi1) = PropConcHandle::new();
                hi1.lock().unwrap_or_else(std::sync::PoisonError::into_inner).try_waits.push_back(Ok(Some(ok_answer(3))));
                let (h2, hi2) = PropConcHandle::new();
                // Refusing on second ask hits into_second_ask() with self.first_ask == None!
                hi2.lock().unwrap_or_else(std::sync::PoisonError::into_inner).try_waits.push_back(Ok(Some(ok_answer(3))));
                conc_port.spawner_mut().spawns.push_back(Ok(h1));
                conc_port.spawner_mut().spawns.push_back(Ok(h2));
                prop_assert_eq!(conc_port.dispatch(make_job(j9, t3, None)), Ok(()));
                drop(conc_port.poll_report()); // Started
                prop_assert_eq!(conc_port.poll_report(), None); // launches second ask
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })), "second refused ask terminates without third ask");

                // Second ask where spawn returns UnconfirmedInitStop (covers start_second_ask false branch of `if let InFlightCliJob::Process`)!
                let (h2u, hi2u) = PropConcHandle::new();
                hi2u.lock().unwrap_or_else(std::sync::PoisonError::into_inner).try_waits.push_back(Ok(Some(ok_answer(3))));
                conc_port.spawner_mut().spawns.push_back(Ok(h2u));
                conc_port.spawner_mut().spawns.push_back(Err(ProcessFailure::with_unconfirmed_stop(
                    ProcessError::IoFailed("second-init-unconf".to_owned()),
                    BoxedSpawnedProcess::new(Box::new(PropStopBox {
                        statuses: VecDeque::from([ProcessStopStatus::ConfirmedStopped(confirmed_witness())]),
                    })),
                )));
                prop_assert_eq!(conc_port.dispatch(make_job(j9, t3, None)), Ok(()));
                drop(conc_port.poll_report()); // Started
                prop_assert_eq!(conc_port.poll_report(), None); // launches second ask -> UnconfirmedInitStop
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { .. })), "second ask UnconfirmedInitStop resolves");

                // DoneOrNotDone where first_ask.again(refused) returns None because rendered prompt is within 10 bytes of MAX_PROMPT_BYTES!
                let probe_prompt_len = match conc_port.producer_provenance(&make_job(j9, t3, None)) {
                    symbiote_runtime::ProducerProvenance::Recorded(rec) => rec.prompt().len(),
                    symbiote_runtime::ProducerProvenance::Synthetic => 2048,
                };
                let pad_len = MAX_PROMPT_BYTES.saturating_sub(probe_prompt_len + 10);
                if let Ok(big_ctx) = Context::try_new(vec!["x".repeat(pad_len)]) {
                    let (hbig, hibig) = PropConcHandle::new();
                    hibig.lock().unwrap_or_else(std::sync::PoisonError::into_inner).try_waits.push_back(Ok(Some(ok_answer(3))));
                    conc_port.spawner_mut().spawns.push_back(Ok(hbig));
                    let big_job = DispatchedJob {
                        job_id: j9,
                        scope: ROOT_SCOPE_ID,
                        transition: t3,
                        input: EffectiveInput::new(cap, big_ctx),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(conc_port.dispatch(big_job), Ok(()));
                    prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Started { .. })), "big prompt dispatches");
                    prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })), "oversize correction prompt skips second ask");
                }

                // UnroutedFailClosed on ConcurrentCliWorkerPort hits prepare_cli_job()? Err inside ConcurrentCliWorkerPort::start!
                let mut fc_conc = ConcurrentCliWorkerPort::with_clock_and_temp_id(
                    CliProviderConfig::agy(),
                    PropConcSpawner::new(None),
                    Arc::clone(&cclock),
                    PropTempId::new(base.clone()),
                    Vec::new(),
                ).with_task_router(fc_router);
                prop_assert_eq!(fc_conc.dispatch(make_job(j1, t4, None)), Ok(()));
                prop_assert!(matches!(fc_conc.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::ValidationRejected, .. })), "concurrent unrouted fail closed");

                // Second ask fails because deadline expired!
                let (h3, hi3) = PropConcHandle::new();
                hi3.lock().unwrap_or_else(std::sync::PoisonError::into_inner).try_waits.push_back(Ok(Some(ok_answer(3))));
                let d_exp = cclock.now_epoch_millis().saturating_add_millis(1_000);
                conc_port.spawner_mut().spawns.push_back(Ok(h3));
                conc_port.spawner_mut().spawns.push_back(Err(ProcessFailure::from_error(ProcessError::SpawnFailed { program: "p".to_owned(), detail: "d".to_owned() })));
                prop_assert_eq!(conc_port.dispatch(make_job(j10, t3, Some(d_exp))), Ok(()));
                drop(conc_port.poll_report()); // Started
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::CapabilityError, .. })), "second ask start failure reported");

                // Pre-expired dispatch -> immediate Failed without Started; spawn Terminal Err -> immediate Failed!
                prop_assert_eq!(conc_port.dispatch(make_job(j11, t1, Some(EpochMillis::from_millis(0)))), Ok(()));
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { reason: FailureKind::TimedOut, .. })), "pre-expired concurrent dispatch");

                // UnconfirmedInitStop -> held_failure_diagnostic, active_job_telemetry ignores it, send_cancel ignores it, poll resolves it!
                conc_port.spawner_mut().spawns.push_back(Err(ProcessFailure::with_unconfirmed_stop(
                    ProcessError::IoFailed("init-unconf".to_owned()),
                    BoxedSpawnedProcess::new(Box::new(PropStopBox {
                        statuses: VecDeque::from([
                            ProcessStopStatus::StillRunning,
                            ProcessStopStatus::ConfirmedStopped(confirmed_witness()),
                        ]),
                    })),
                )));
                prop_assert_eq!(conc_port.dispatch(make_job(j11, t1, None)), Ok(()));
                prop_assert_eq!(conc_port.held_failure_diagnostic(j11).map(|d| d.class()), Some(CliFailureClass::PollFailed));
                prop_assert!(conc_port.active_job_telemetry().is_empty());
                conc_port.send_cancel(j11, CancelSignal::FenceRetired);
                drop(conc_port.poll_report()); // Started
                prop_assert_eq!(conc_port.poll_report(), None); // StillRunning
                prop_assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Failed { .. })), "init unconfirmed stop resolves");
            }

            // Clean up temp base!
            drop(fs::remove_dir_all(&base));
        }
    }
}
