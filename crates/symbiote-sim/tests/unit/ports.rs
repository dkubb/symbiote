use core::num::NonZeroU32;
use core::time::Duration;
use std::path::PathBuf;
use std::sync::Arc;

use symbiote_atlas::{composite_step, sequence};
use symbiote_context::{Context, ContextId};
use symbiote_event_log::{CausalDepth, EventId, ProducerId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, CreatedJobSummary, EpochMillis, ExecutionState, JobId, ROOT_SCOPE_ID,
    RevisionId, ScopeInstanceId, SessionId,
};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{
    ArtifactLookup, ArtifactStatus, ArtifactStore as _, ClockPort as _, ContextStoreSink as _,
    DrainWaitKind, DrainWaitPort as _, ManualClock, MonotonicInstant, RuntimeEnv as _, StoreError,
    TempIdPort as _,
};
use symbiote_scheduler::Ranker as _;

use super::{
    SimArtifactStore, SimClock, SimContextStoreSink, SimDrainWaitPort, SimEnv, SimRanker,
    SimTempIdPort,
};
use crate::fault::Percent;
use crate::rng::{SimRng, SimSeed};

fn sample_job(job_id: JobId) -> CreatedJobSummary {
    CreatedJobSummary {
        job_id,
        session_id: SessionId::const_new::<1>(),
        scope: ROOT_SCOPE_ID,
        revision: RevisionId::const_new::<1>(),
        transition: TransitionId::const_new::<1>(),
        capability: CapabilityId::const_new::<1>(),
        causal_depth: CausalDepth::ZERO,
    }
}

fn build_non_empty_state(
    event_seq: u64,
    job_id: JobId,
    child_scope: ScopeInstanceId,
) -> Result<ExecutionState, String> {
    let inner = sequence(vec![CapabilityId::const_new::<2>()])
        .map_err(|err| format!("valid inner workflow: {err}"))?;
    let wf = composite_step(inner).map_err(|err| format!("valid composite workflow: {err}"))?;
    let ev_start =
        EventId::try_new(1, event_seq).map_err(|err| format!("valid start event: {err}"))?;
    let ev_enter =
        EventId::try_new(1, event_seq + 1).map_err(|err| format!("valid enter event: {err}"))?;
    let ev_job =
        EventId::try_new(1, event_seq + 2).map_err(|err| format!("valid job event: {err}"))?;
    let mut state = ExecutionState::new();
    drop(
        state
            .apply(Proposal::new(
                ev_start,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                },
            ))
            .map_err(|err| format!("start session: {err}"))?,
    );
    drop(
        state
            .apply(Proposal::new(
                ev_enter,
                Command::EnterComposite {
                    parent_scope: ROOT_SCOPE_ID,
                    child_scope,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                    entry_context_id: ContextId::const_new::<1>(),
                },
            ))
            .map_err(|err| format!("enter composite: {err}"))?,
    );
    drop(
        state
            .apply(Proposal::new(
                ev_job,
                Command::CreateJob {
                    scope: child_scope,
                    job: job_id,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                },
            ))
            .map_err(|err| format!("create job: {err}"))?,
    );
    Ok(state)
}

mod sim_drain_wait_port {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn advances_virtual_time_and_records_waits_without_blocking() {
            let standalone = SimDrainWaitPort::default();
            assert_eq!(standalone.total_wait_count(), 0);
            assert_eq!(standalone.total_waited_millis(), 0);

            let fresh = SimDrainWaitPort::new();
            fresh.wait(DrainWaitKind::BlockedPoll, Duration::from_millis(10));
            assert_eq!(fresh.wait_count(DrainWaitKind::BlockedPoll), 1);
            assert_eq!(fresh.total_waited_millis(), 10);
            assert_eq!(fresh.clock().now(), MonotonicInstant::from_millis(10));

            let clock = Arc::new(ManualClock::at(MonotonicInstant::from_millis(50)));
            let wait = SimDrainWaitPort::with_clock(Arc::clone(&clock));
            wait.wait(DrainWaitKind::WorkerDrain, Duration::from_secs(5));
            wait.wait(DrainWaitKind::OrphanCleanup, Duration::from_millis(25));
            assert_eq!(wait.wait_count(DrainWaitKind::BlockedPoll), 0);
            assert_eq!(wait.wait_count(DrainWaitKind::WorkerDrain), 1);
            assert_eq!(wait.wait_count(DrainWaitKind::OrphanCleanup), 1);
            assert_eq!(wait.total_wait_count(), 2);
            assert_eq!(wait.total_waited_millis(), 5_025);
            assert_eq!(clock.now(), MonotonicInstant::from_millis(5_075));
        }
    }
}

mod sim_temp_id_port {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn returns_configured_temp_dir_owner_id_and_deterministic_counters() {
            let owner = NonZeroU32::MIN.saturating_add(41);
            let port = SimTempIdPort::new("sim-temp-root", owner)
                .with_initial_seq(10)
                .with_nonce_base(0xABCD);
            assert_eq!(port.temp_dir(), PathBuf::from("sim-temp-root"));
            assert_eq!(port.owner_id(), owner);
            assert_eq!(port.next_seq(), 10);
            assert_eq!(port.next_seq(), 11);
            assert_eq!(port.next_nonce(0), 0xABCD);
            assert_eq!(port.next_nonce(2), 0xABCF);
        }
    }
}

mod sim_clock {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn initializes_monotonic_and_epoch_timestamps_at_zero() {
            let clock = SimClock::new();
            assert_eq!(clock.now(), MonotonicInstant::ZERO);
            assert_eq!(clock.now_epoch_millis(), EpochMillis::ZERO);
            assert_eq!(SimClock::default().now(), MonotonicInstant::ZERO);
        }
    }

    mod with_origin {
        use super::*;

        #[test]
        fn anchors_initial_monotonic_and_wall_clock_origin() {
            let clock = SimClock::with_origin(
                MonotonicInstant::from_millis(10),
                EpochMillis::from_millis(1_000),
            );
            assert_eq!(clock.now(), MonotonicInstant::from_millis(10));
            assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(1_010));
        }
    }

    mod advance {
        use super::*;

        #[test]
        fn advances_virtual_monotonic_time_and_returns_updated_instant() {
            let clock = SimClock::with_origin(
                MonotonicInstant::from_millis(10),
                EpochMillis::from_millis(1_000),
            );
            let after = clock.advance(Duration::from_millis(15));
            assert_eq!(after, MonotonicInstant::from_millis(25));
            assert_eq!(clock.now(), MonotonicInstant::from_millis(25));
        }
    }

    mod clock_port {
        use super::*;

        mod now {
            use super::*;

            #[test]
            fn returns_current_monotonic_instant() {
                let clock = SimClock::with_origin(
                    MonotonicInstant::from_millis(42),
                    EpochMillis::from_millis(500),
                );
                assert_eq!(clock.now(), MonotonicInstant::from_millis(42));
                let _ = clock.advance(Duration::from_millis(8));
                assert_eq!(clock.now(), MonotonicInstant::from_millis(50));
            }
        }

        mod now_epoch_millis {
            use super::*;

            #[test]
            fn adds_wall_clock_origin_to_monotonic_instant() {
                let clock = SimClock::with_origin(
                    MonotonicInstant::from_millis(10),
                    EpochMillis::from_millis(1_000),
                );
                assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(1_010));
                let _ = clock.advance(Duration::from_millis(40));
                assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(1_050));
            }
        }

        mod sleep {
            use super::*;

            #[test]
            fn advances_virtual_clock_immediately_without_blocking() {
                let clock = SimClock::new();
                clock.sleep(Duration::from_millis(25));
                assert_eq!(clock.now(), MonotonicInstant::from_millis(25));
                assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(25));
            }
        }
    }
}

mod sim_env {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn constructs_default_env_starting_at_initial_counters() {
            let mut env = SimEnv::new();
            assert_eq!(env, SimEnv::default());
            assert_eq!(env.next_job_id(), Ok(JobId::const_new::<1>()));
        }
    }

    mod runtime_env {
        use super::*;

        mod next_event_id {
            use super::*;

            #[test]
            fn allocates_strictly_increasing_event_ids_per_producer() -> Result<(), String> {
                let mut env = SimEnv::new();
                let primary = ProducerId::const_new::<7>();
                let secondary = ProducerId::const_new::<2>();
                let primary_first =
                    EventId::try_new(7, 1).map_err(|err| format!("event 7:1: {err}"))?;
                let primary_second =
                    EventId::try_new(7, 2).map_err(|err| format!("event 7:2: {err}"))?;
                let secondary_first =
                    EventId::try_new(2, 1).map_err(|err| format!("event 2:1: {err}"))?;
                assert_eq!(env.next_event_id(primary), Ok(primary_first));
                assert_eq!(env.next_event_id(primary), Ok(primary_second));
                assert_eq!(env.next_event_id(secondary), Ok(secondary_first));
                Ok(())
            }
        }

        mod next_job_id {
            use super::*;

            #[test]
            fn allocates_strictly_increasing_job_ids() {
                let mut env = SimEnv::new();
                assert_eq!(env.next_job_id(), Ok(JobId::const_new::<1>()));
                assert_eq!(env.next_job_id(), Ok(JobId::const_new::<2>()));
            }
        }

        mod next_scope_id {
            use super::*;

            #[test]
            fn allocates_strictly_increasing_scope_ids() {
                let mut env = SimEnv::new();
                assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<2>()));
                assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<3>()));
            }
        }

        mod next_revision_id {
            use super::*;

            #[test]
            fn allocates_strictly_increasing_revision_ids() {
                let mut env = SimEnv::new();
                assert_eq!(env.next_revision_id(), Ok(RevisionId::const_new::<2>()));
                assert_eq!(env.next_revision_id(), Ok(RevisionId::const_new::<3>()));
            }
        }

        mod diagnostic_timestamp {
            use super::*;

            #[test]
            fn advances_only_when_allocations_occur() {
                let mut env = SimEnv::new();
                let t0 = env.diagnostic_timestamp();
                assert_eq!(env.diagnostic_timestamp(), t0);
                assert_eq!(env.next_job_id(), Ok(JobId::const_new::<1>()));
                assert!(env.diagnostic_timestamp() > t0);
            }
        }

        mod advance_past_state {
            use super::*;

            #[test]
            fn advances_counters_strictly_past_replayed_identifiers() -> Result<(), String> {
                let state = build_non_empty_state(
                    7,
                    JobId::const_new::<12>(),
                    ScopeInstanceId::const_new::<5>(),
                )?;
                let mut env = SimEnv::new();
                env.advance_past_state(&state.view());
                let expected_ev =
                    EventId::try_new(1, 10).map_err(|err| format!("expected event: {err}"))?;
                assert_eq!(env.next_job_id(), Ok(JobId::const_new::<13>()));
                assert_eq!(env.next_scope_id(), Ok(ScopeInstanceId::const_new::<6>()));
                assert_eq!(env.next_event_id(ProducerId::const_new::<1>()), Ok(expected_ev));
                Ok(())
            }
        }
    }
}

mod sim_context_store_sink {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn constructs_empty_sink_with_configured_seed_and_fault_rate() -> Result<(), String> {
            let sink = SimContextStoreSink::<String>::new(SimSeed::new(7), Percent::ZERO);
            assert_eq!(sink.persisted_count(), 0);
            let mut faulty = SimContextStoreSink::<String>::new(SimSeed::new(7), Percent::HUNDRED);
            let ctx = Context::try_new(vec!["x".to_owned()])
                .map_err(|err| format!("valid ctx: {err}"))?;
            assert!(matches!(
                faulty.persist_context(ContextId::const_new::<1>(), &ctx),
                Err(StoreError::Io {
                    op: symbiote_runtime::StoreIoOp::WriteFile,
                    kind: symbiote_runtime::StoreIoErrorKind::Interrupted,
                })
            ));
            let half =
                Percent::try_new(50).map_err(|err| format!("valid 50% fault rate: {err}"))?;
            let mut seeded = SimContextStoreSink::new(SimSeed::new(19), half);
            let mut expected_rng = SimRng::new(SimSeed::new(19));
            let mut expected_count = 0usize;
            for offset in 1u64..=8 {
                let id = ContextId::try_from_u64(offset).ok_or("valid id")?;
                let item_ctx = Context::try_new(vec![format!("new-{offset}")])
                    .map_err(|err| format!("valid ctx: {err}"))?;
                let should_fail = expected_rng.chance_percent(50);
                assert_eq!(seeded.persist_context(id, &item_ctx).is_err(), should_fail);
                if !should_fail {
                    expected_count += 1;
                }
            }
            assert_eq!(seeded.persisted_count(), expected_count);
            Ok(())
        }
    }

    mod persisted_count {
        use super::*;

        #[test]
        fn tracks_distinct_persisted_bindings() -> Result<(), String> {
            let ctx_a = Context::try_new(vec!["a".to_owned()])
                .map_err(|err| format!("valid ctx a: {err}"))?;
            let ctx_b = Context::try_new(vec!["b".to_owned()])
                .map_err(|err| format!("valid ctx b: {err}"))?;
            let mut sink = SimContextStoreSink::new(SimSeed::new(7), Percent::ZERO);
            assert_eq!(sink.persisted_count(), 0);
            assert_eq!(sink.persist_context(ContextId::const_new::<1>(), &ctx_a), Ok(()));
            assert_eq!(sink.persisted_count(), 1);
            assert_eq!(sink.persist_context(ContextId::const_new::<2>(), &ctx_b), Ok(()));
            assert_eq!(sink.persisted_count(), 2);
            Ok(())
        }
    }

    mod context_store_sink {
        use super::*;

        mod persist_context {
            use super::*;

            #[test]
            fn rejects_reused_ids_duplicate_values_and_seeded_faults() -> Result<(), String> {
                let ctx_a = Context::try_new(vec!["a".to_owned()])
                    .map_err(|err| format!("valid ctx a: {err}"))?;
                let ctx_b = Context::try_new(vec!["b".to_owned()])
                    .map_err(|err| format!("valid ctx b: {err}"))?;
                let id_1 = ContextId::const_new::<1>();
                let id_2 = ContextId::const_new::<2>();
                let id_3 = ContextId::const_new::<3>();

                let mut sink = SimContextStoreSink::new(SimSeed::new(7), Percent::ZERO);
                assert_eq!(sink.persist_context(id_1, &ctx_a), Ok(()));
                // Repeated persistence of same id is rejected.
                assert_eq!(
                    sink.persist_context(id_1, &ctx_a),
                    Err(StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::DuplicateContextId(id_1)
                    ))
                );
                assert_eq!(
                    sink.persist_context(id_1, &ctx_b),
                    Err(StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::DuplicateContextId(id_1)
                    ))
                );
                // Duplicate value under a distinct id is rejected.
                assert_eq!(
                    sink.persist_context(id_2, &ctx_a),
                    Err(StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::DuplicateContextValue {
                            existing: id_1,
                        }
                    ))
                );
                // Distinct value under distinct id succeeds (exercises non-matching scan arm).
                assert_eq!(sink.persist_context(id_2, &ctx_b), Ok(()));
                assert_eq!(
                    sink.persist_context(id_3, &ctx_b),
                    Err(StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::DuplicateContextValue {
                            existing: id_2,
                        }
                    ))
                );
                assert_eq!(sink.persisted_count(), 2);
                assert_eq!(sink.ensure_persisted(id_1, &ctx_a), Ok(()));
                assert_eq!(sink.ensure_persisted(id_2, &ctx_b), Ok(()));

                // Intermediate fault rate follows exact seeded RNG outcomes.
                let half = Percent::try_new(50).map_err(|err| format!("valid 50% rate: {err}"))?;
                let mut seeded = SimContextStoreSink::new(SimSeed::new(19), half);
                let mut rng = SimRng::new(SimSeed::new(19));
                for offset in 10u64..18 {
                    let id = ContextId::try_from_u64(offset).ok_or("valid id")?;
                    let ctx = Context::try_new(vec![format!("item-{offset}")])
                        .map_err(|err| format!("valid ctx: {err}"))?;
                    assert_eq!(seeded.persist_context(id, &ctx).is_err(), rng.chance_percent(50));
                }
                Ok(())
            }
        }

        mod ensure_persisted {
            use super::*;

            #[test]
            fn accepts_exact_bindings_and_rejects_missing_or_mismatched() -> Result<(), String> {
                let ctx_a = Context::try_new(vec!["a".to_owned()])
                    .map_err(|err| format!("valid ctx a: {err}"))?;
                let ctx_b = Context::try_new(vec!["b".to_owned()])
                    .map_err(|err| format!("valid ctx b: {err}"))?;
                let id_1 = ContextId::const_new::<1>();
                let id_2 = ContextId::const_new::<2>();

                let mut sink = SimContextStoreSink::new(SimSeed::new(7), Percent::ZERO);
                assert_eq!(
                    sink.ensure_persisted(id_1, &ctx_a),
                    Err(StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::MissingDurableContext(id_1)
                    ))
                );
                assert_eq!(sink.persist_context(id_1, &ctx_a), Ok(()));
                assert_eq!(sink.ensure_persisted(id_1, &ctx_a), Ok(()));
                assert_eq!(
                    sink.ensure_persisted(id_1, &ctx_b),
                    Err(StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::ContextMismatch(id_1)
                    ))
                );
                assert_eq!(
                    sink.ensure_persisted(id_2, &ctx_a),
                    Err(StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::MissingDurableContext(id_2)
                    ))
                );
                Ok(())
            }
        }
    }
}

mod sim_artifact_store {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn constructs_empty_store_with_configured_seed_and_fault_rate() -> Result<(), String> {
            let mut clean = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
            assert!(clean.put(b"ok").is_ok());
            let mut faulty = SimArtifactStore::new(SimSeed::new(11), Percent::HUNDRED);
            assert!(faulty.put(b"fail").is_err());
            let half =
                Percent::try_new(50).map_err(|err| format!("valid 50% fault rate: {err}"))?;
            let mut seeded = SimArtifactStore::new(SimSeed::new(23), half);
            let mut expected_rng = SimRng::new(SimSeed::new(23));
            for step in 0u8..8 {
                let should_fail = expected_rng.chance_percent(50);
                let outcome = seeded.put(&[step]);
                assert_eq!(outcome.is_err(), should_fail);
                if let Ok(digest) = outcome {
                    assert_eq!(seeded.get(&digest), ArtifactLookup::Available(vec![step]));
                }
            }
            Ok(())
        }
    }

    mod set_status_override {
        use super::*;

        #[test]
        fn overrides_lookup_disposition_for_stored_digest() -> Result<(), String> {
            let mut store = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
            let digest = store.put(b"payload").map_err(|err| format!("put failed: {err}"))?;
            store.set_status_override(digest.clone(), ArtifactStatus::Redacted);
            assert_eq!(store.get(&digest), ArtifactLookup::Unavailable(ArtifactStatus::Redacted));
            Ok(())
        }
    }

    mod artifact_store {
        use super::*;

        mod put {
            use super::*;

            #[test]
            fn persists_payloads_and_injects_seeded_intermediate_faults() -> Result<(), String> {
                let mut store = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
                let digest = store.put(b"payload").map_err(|err| format!("put failed: {err}"))?;
                assert_eq!(store.get(&digest), ArtifactLookup::Available(b"payload".to_vec()));

                let half = Percent::try_new(50).map_err(|err| format!("valid 50% rate: {err}"))?;
                let mut seeded = SimArtifactStore::new(SimSeed::new(23), half);
                let mut rng = SimRng::new(SimSeed::new(23));
                for step in 0u8..8 {
                    let expected_fail = rng.chance_percent(50);
                    let outcome = seeded.put(&[step]);
                    assert_eq!(outcome.is_err(), expected_fail);
                    if let Ok(d) = outcome {
                        assert_eq!(seeded.get(&d), ArtifactLookup::Available(vec![step]));
                    }
                }
                Ok(())
            }
        }

        mod get {
            use super::*;

            #[test]
            fn returns_available_bytes_or_unavailable_for_missing_digest() -> Result<(), String> {
                let mut store = SimArtifactStore::new(SimSeed::new(11), Percent::ZERO);
                let digest = store.put(b"payload").map_err(|err| format!("put failed: {err}"))?;
                assert_eq!(store.get(&digest), ArtifactLookup::Available(b"payload".to_vec()));
                let other_store = SimArtifactStore::new(SimSeed::new(12), Percent::ZERO);
                assert_eq!(
                    other_store.get(&digest),
                    ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                );
                Ok(())
            }
        }
    }
}

mod sim_ranker {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn stores_distinct_seeds_for_ranking() {
            let a = SimRanker::new(SimSeed::new(99));
            let b = SimRanker::new(SimSeed::new(99));
            let c = SimRanker::new(SimSeed::new(100));
            assert_eq!(a, b);
            assert_ne!(a, c);
        }
    }

    mod ranker {
        use super::*;

        mod rank {
            use super::*;

            #[test]
            fn varies_across_distinct_jobs_and_seeds_while_remaining_deterministic() {
                let job_a = sample_job(JobId::const_new::<42>());
                let job_b = sample_job(JobId::const_new::<43>());
                let r1 = SimRanker::new(SimSeed::new(99));
                let r2 = SimRanker::new(SimSeed::new(99));
                let r3 = SimRanker::new(SimSeed::new(100));
                assert_eq!(r1.rank(&job_a), r2.rank(&job_a));
                assert_ne!(r1.rank(&job_a), r3.rank(&job_a));
                assert_ne!(r1.rank(&job_a), r1.rank(&job_b));
                assert_ne!(r1.rank(&job_a), 99);
            }
        }
    }
}

#[cfg(feature = "adapters")]
mod sim_process_runner {
    use symbiote_adapter_cli::{
        CommandArgs, CommandSpec, CommandStdin, ProcessError, ProcessExit, ProcessOutput,
        ProcessRunner as _, ProgramName,
    };

    use super::super::SimProcessRunner;

    fn sample_spec(name: &str) -> Result<CommandSpec, String> {
        let program =
            ProgramName::try_new(name).map_err(|err| format!("valid program {name}: {err}"))?;
        Ok(CommandSpec {
            program,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        })
    }

    mod new {
        use super::*;

        #[test]
        fn constructs_empty_runner_with_no_recorded_commands() -> Result<(), String> {
            let mut runner = SimProcessRunner::new();
            assert_eq!(runner, SimProcessRunner::default());
            assert_eq!(runner.recorded(), []);
            let spec = sample_spec("codex")?;
            assert_eq!(runner.run(&spec), Err(ProcessError::NoScriptedResponse));
            Ok(())
        }
    }

    mod push_result {
        use super::*;

        #[test]
        fn enqueues_both_output_and_error_variants_in_fifo_order() -> Result<(), String> {
            let spec = sample_spec("codex")?;
            let out = ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new());
            let err = ProcessError::IoFailed("boom".to_owned());

            let mut runner = SimProcessRunner::new();
            runner.push_result(Ok(out.clone()));
            runner.push_result(Err(err.clone()));
            assert_eq!(runner.run(&spec), Ok(out));
            assert_eq!(runner.run(&spec), Err(err));
            Ok(())
        }
    }

    mod recorded {
        use super::*;

        #[test]
        fn returns_executed_command_specs_in_call_order() -> Result<(), String> {
            let spec_a = sample_spec("codex")?;
            let spec_b = sample_spec("agy")?;
            let mut runner = SimProcessRunner::new();
            assert_eq!(runner.recorded(), []);
            drop(runner.run(&spec_a));
            drop(runner.run(&spec_b));
            assert_eq!(runner.recorded(), &[spec_a, spec_b]);
            Ok(())
        }
    }

    mod process_runner {
        use super::*;

        mod run {
            use super::*;

            #[test]
            fn replays_scripted_outcomes_and_records_specs() -> Result<(), String> {
                let spec = sample_spec("codex")?;
                let out = ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new());
                let mut runner = SimProcessRunner::new();
                runner.push_result(Ok(out.clone()));
                runner.push_result(Err(ProcessError::IoFailed("boom".to_owned())));
                assert_eq!(runner.run(&spec), Ok(out));
                assert_eq!(runner.run(&spec), Err(ProcessError::IoFailed("boom".to_owned())));
                assert_eq!(runner.recorded(), &[spec.clone(), spec]);
                Ok(())
            }
        }

        mod prepare_threaded {
            use super::*;

            #[test]
            fn advances_shared_queue_and_records_on_parent() -> Result<(), String> {
                let spec_a = sample_spec("codex")?;
                let spec_b = sample_spec("agy")?;
                let out =
                    ProcessOutput::new(ProcessExit::SUCCESS, "first".to_owned(), String::new());
                let err = ProcessError::IoFailed("second".to_owned());

                let mut parent = SimProcessRunner::new();
                parent.push_result(Ok(out.clone()));
                parent.push_result(Err(err.clone()));

                let mut worker_a = parent.prepare_threaded(&spec_a);
                let mut worker_b = parent.prepare_threaded(&spec_b);
                assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                assert_eq!(worker_a.run(&spec_a), Ok(out));
                assert_eq!(worker_b.run(&spec_b), Err(err));
                Ok(())
            }
        }

        mod prepare_threaded_with {
            use super::*;

            #[test]
            fn advances_shared_queue_and_records_on_parent_ignoring_fallback() -> Result<(), String>
            {
                let spec_a = sample_spec("codex")?;
                let spec_b = sample_spec("agy")?;
                let out =
                    ProcessOutput::new(ProcessExit::SUCCESS, "first".to_owned(), String::new());
                let err = ProcessError::IoFailed("second".to_owned());

                let mut parent = SimProcessRunner::new();
                parent.push_result(Ok(out.clone()));
                parent.push_result(Err(err.clone()));

                let mut worker_a = parent.prepare_threaded_with(&spec_a, SimProcessRunner::new());
                let mut worker_b = parent.prepare_threaded_with(&spec_b, SimProcessRunner::new());
                assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                assert_eq!(worker_a.run(&spec_a), Ok(out));
                assert_eq!(worker_b.run(&spec_b), Err(err));
                Ok(())
            }
        }
    }
}

#[cfg(feature = "adapters")]
mod sim_http_transport {
    use symbiote_adapter_llm::{
        EndpointUrl, HttpBody, HttpHeaders, HttpRequest, HttpResponse, HttpStatusCode,
        HttpTransport as _, TimeoutSecs, TransportError,
    };

    use super::super::SimHttpTransport;

    fn sample_request(body_text: &str) -> Result<HttpRequest, String> {
        let url = EndpointUrl::try_new("https://api.example.test/v1/responses".to_owned())
            .map_err(|err| format!("valid url: {err}"))?;
        let body =
            HttpBody::try_new(body_text.to_owned()).map_err(|err| format!("valid body: {err}"))?;
        Ok(HttpRequest {
            url,
            headers: HttpHeaders::empty(),
            body,
            timeout_secs: TimeoutSecs::const_new::<30>(),
        })
    }

    mod new {
        use super::*;

        #[test]
        fn constructs_empty_transport_with_no_recorded_requests() -> Result<(), String> {
            let mut transport = SimHttpTransport::new();
            assert_eq!(transport, SimHttpTransport::default());
            assert_eq!(transport.recorded(), []);
            let req = sample_request("{\"ok\":true}")?;
            assert_eq!(transport.post_json(&req), Err(TransportError::NoScriptedResponse));
            Ok(())
        }
    }

    mod push_result {
        use super::*;

        #[test]
        fn enqueues_both_response_and_error_variants_in_fifo_order() -> Result<(), String> {
            let req = sample_request("{\"ok\":true}")?;
            let resp = HttpResponse {
                status_code: HttpStatusCode::OK,
                body: symbiote_adapter_llm::HttpResponseBody::try_new("done".to_owned())
                    .map_err(|e| e.to_string())?,
            };
            let err = TransportError::IoFailed("drop".to_owned());

            let mut transport = SimHttpTransport::new();
            transport.push_result(Ok(resp.clone()));
            transport.push_result(Err(err.clone()));
            assert_eq!(transport.post_json(&req), Ok(resp));
            assert_eq!(transport.post_json(&req), Err(err));
            Ok(())
        }
    }

    mod recorded {
        use super::*;

        #[test]
        fn returns_sent_requests_in_call_order() -> Result<(), String> {
            let req_a = sample_request("{\"req\":1}")?;
            let req_b = sample_request("{\"req\":2}")?;
            let mut transport = SimHttpTransport::new();
            assert_eq!(transport.recorded(), []);
            drop(transport.post_json(&req_a));
            drop(transport.post_json(&req_b));
            assert_eq!(transport.recorded(), &[req_a, req_b]);
            Ok(())
        }
    }

    mod http_transport {
        use super::*;

        mod post_json {
            use super::*;

            #[test]
            fn replays_scripted_responses_and_errors_and_records_requests() -> Result<(), String> {
                let req = sample_request("{\"ok\":true}")?;
                let resp = HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: symbiote_adapter_llm::HttpResponseBody::try_new("done".to_owned())
                        .map_err(|e| e.to_string())?,
                };
                let mut transport = SimHttpTransport::new();
                transport.push_result(Ok(resp.clone()));
                transport.push_result(Err(TransportError::IoFailed("drop".to_owned())));
                assert_eq!(transport.post_json(&req), Ok(resp));
                assert_eq!(
                    transport.post_json(&req),
                    Err(TransportError::IoFailed("drop".to_owned()))
                );
                assert_eq!(transport.recorded(), &[req.clone(), req]);
                Ok(())
            }
        }

        mod prepare_threaded {
            use super::*;

            #[test]
            fn advances_shared_queue_and_records_on_parent() -> Result<(), String> {
                let req_a = sample_request("{\"req\":1}")?;
                let req_b = sample_request("{\"req\":2}")?;
                let resp = HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: symbiote_adapter_llm::HttpResponseBody::try_new("first".to_owned())
                        .map_err(|e| e.to_string())?,
                };
                let err = TransportError::IoFailed("second".to_owned());

                let mut parent = SimHttpTransport::new();
                parent.push_result(Ok(resp.clone()));
                parent.push_result(Err(err.clone()));

                let mut worker_a = parent.prepare_threaded(&req_a);
                let mut worker_b = parent.prepare_threaded(&req_b);
                assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                assert_eq!(worker_a.post_json(&req_a), Ok(resp));
                assert_eq!(worker_b.post_json(&req_b), Err(err));
                Ok(())
            }
        }

        mod prepare_threaded_with {
            use super::*;

            #[test]
            fn advances_shared_queue_and_records_on_parent_ignoring_fallback() -> Result<(), String>
            {
                let req_a = sample_request("{\"req\":1}")?;
                let req_b = sample_request("{\"req\":2}")?;
                let resp = HttpResponse {
                    status_code: HttpStatusCode::OK,
                    body: symbiote_adapter_llm::HttpResponseBody::try_new("first".to_owned())
                        .map_err(|e| e.to_string())?,
                };
                let err = TransportError::IoFailed("second".to_owned());

                let mut parent = SimHttpTransport::new();
                parent.push_result(Ok(resp.clone()));
                parent.push_result(Err(err.clone()));

                let mut worker_a = parent.prepare_threaded_with(&req_a, SimHttpTransport::new());
                let mut worker_b = parent.prepare_threaded_with(&req_b, SimHttpTransport::new());
                assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                assert_eq!(worker_a.post_json(&req_a), Ok(resp));
                assert_eq!(worker_b.post_json(&req_b), Err(err));
                Ok(())
            }
        }
    }
}

#[cfg(feature = "adapters")]
mod sim_child_script {
    use symbiote_adapter_cli::{GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, ProcessExit};

    use super::super::{SimChildScript, SimOutputPlan, SimStdinPlan};

    #[test]
    fn completed_and_running_builders_populate_expected_defaults() {
        let done =
            SimChildScript::completed(ProcessExit::SUCCESS, b"out".to_vec(), b"err".to_vec());
        assert_eq!(done.leader_polls.front(), Some(&Ok(LeaderPollStatus::ExitedUnreaped)));
        assert_eq!(done.try_wait_outcomes.front(), Some(&Ok(Some(ProcessExit::SUCCESS))));
        assert_eq!(done.group_kill_outcomes.front(), Some(&Ok(GroupKillOutcome::Signaled)));
        assert_eq!(done.direct_kill_outcomes.front(), Some(&Ok(())));
        assert_eq!(done.group_probe_outcomes.front(), Some(&Ok(GroupProbeStatus::NoLiveMembers)));
        assert_eq!(done.reaped_absent_outcomes.front(), Some(&Ok(true)));
        assert_eq!(done.stdin_plan, SimStdinPlan::FromSpec);
        assert_eq!(done.stdout_plan, SimOutputPlan::Bytes(b"out".to_vec()));
        assert_eq!(done.stderr_plan, SimOutputPlan::Bytes(b"err".to_vec()));

        let running = SimChildScript::running();
        assert!(running.leader_polls.is_empty());
        assert_eq!(running.try_wait_outcomes.front(), Some(&Ok(Some(ProcessExit::Signaled))));
    }
}

#[cfg(feature = "adapters")]
mod sim_managed_child {
    use std::collections::VecDeque;

    use symbiote_adapter_cli::{
        ChildEnvPolicy, CommandArgs, CommandSpec, CommandStdin, GroupKillOutcome, GroupProbeStatus,
        LeaderPollStatus, ManagedChildPort as _, ProcessControlPort as _, ProcessExit, ProgramName,
    };

    use super::super::{SimChildScript, SimProcessControlPort};

    #[test]
    fn replays_scripted_faults_and_disables_orphan_adoption_on_drop() -> Result<(), String> {
        let mut control = SimProcessControlPort::new();
        let mut script = SimChildScript::running();
        script.leader_polls =
            VecDeque::from([Ok(LeaderPollStatus::Running), Err("poll err".to_owned())]);
        script.try_wait_outcomes =
            VecDeque::from([Ok(None), Ok(Some(ProcessExit::Signaled)), Err("reap err".to_owned())]);
        script.group_kill_outcomes =
            VecDeque::from([Ok(GroupKillOutcome::PermissionDenied), Err("gkill err".to_owned())]);
        script.direct_kill_outcomes = VecDeque::from([Ok(()), Err("dkill err".to_owned())]);
        script.zombie_probe_outcomes = VecDeque::from([Ok(true), Err("zprobe err".to_owned())]);
        script.group_probe_outcomes = VecDeque::from([
            Ok(GroupProbeStatus::RestrictedVisibility),
            Err("gprobe err".to_owned()),
        ]);
        script.reaped_absent_outcomes = VecDeque::from([Ok(false), Err("absent err".to_owned())]);
        control.push_child(script);

        let spec = CommandSpec {
            program: ProgramName::try_new("agy".to_owned()).map_err(|err| err.to_string())?,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let mut child = control
            .spawn_child(&spec, &ChildEnvPolicy::minimal())
            .map_err(|err| err.to_string())?;
        assert!(!child.adopt_orphan_on_drop());
        assert_eq!(child.poll_leader_state().ok(), Some(LeaderPollStatus::Running));
        assert!(child.poll_leader_state().is_err());
        assert_eq!(child.poll_leader_state().ok(), Some(LeaderPollStatus::Running));

        assert_eq!(child.try_wait_exit().ok(), Some(None));
        assert_eq!(child.try_wait_exit().ok(), Some(Some(ProcessExit::Signaled)));
        assert!(child.try_wait_exit().is_err());
        assert_eq!(child.try_wait_exit().ok(), Some(None));

        assert_eq!(child.kill_process_group().ok(), Some(GroupKillOutcome::PermissionDenied));
        assert!(child.kill_process_group().is_err());
        assert_eq!(child.kill_process_group().ok(), Some(GroupKillOutcome::Signaled));

        assert!(child.kill_direct_child().is_ok());
        assert!(child.kill_direct_child().is_err());
        assert!(child.kill_direct_child().is_ok());

        assert_eq!(child.probe_group_has_only_zombies().ok(), Some(true));
        assert!(child.probe_group_has_only_zombies().is_err());
        assert_eq!(child.probe_group_has_only_zombies().ok(), Some(false));

        assert_eq!(child.probe_group_stopped().ok(), Some(GroupProbeStatus::RestrictedVisibility));
        assert!(child.probe_group_stopped().is_err());
        assert_eq!(child.probe_group_stopped().ok(), Some(GroupProbeStatus::NoLiveMembers));

        assert_eq!(child.probe_reaped_group_absent().ok(), Some(false));
        assert!(child.probe_reaped_group_absent().is_err());
        assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));

        assert_eq!(control.spawn_count(), 1);
        assert_eq!(control.group_kill_calls(), 3);
        assert_eq!(control.direct_kill_calls(), 3);
        assert_eq!(control.zombie_probe_calls(), 3);
        assert_eq!(control.group_probe_calls(), 3);
        assert_eq!(control.reaped_absent_probe_calls(), 3);
        Ok(())
    }
}

#[cfg(feature = "adapters")]
mod sim_process_control_port {
    use std::sync::Arc;

    use symbiote_adapter_cli::{
        ChildEnvPolicy, CommandArgs, CommandSpec, CommandStdin, ProcessControlPort as _,
        ProcessError, ProcessExit, ProcessOutput, ProcessRunner as _, ProgramName,
        StdProcessRunner, StdinDeliveryState,
    };

    use super::super::{
        SimChildScript, SimClock, SimOutputPlan, SimProcessControlPort, SimStdinPlan,
    };

    fn sample_spec(stdin: &str) -> Result<CommandSpec, String> {
        Ok(CommandSpec {
            program: ProgramName::try_new("codex".to_owned()).map_err(|err| err.to_string())?,
            args: CommandArgs::empty(),
            stdin: CommandStdin::try_new(stdin.to_owned()).map_err(|err| err.to_string())?,
            working_dir: None,
        })
    }

    #[test]
    fn drives_std_process_runner_across_stdin_output_and_spawn_plans() -> Result<(), String> {
        let clock = Arc::new(SimClock::new());
        let mut control = SimProcessControlPort::new();
        control.push_child(SimChildScript::completed(
            ProcessExit::SUCCESS,
            b"a".to_vec(),
            Vec::new(),
        ));
        let mut broken_pipe =
            SimChildScript::completed(ProcessExit::SUCCESS, b"b".to_vec(), Vec::new());
        broken_pipe.stdin_plan = SimStdinPlan::BrokenPipe;
        control.push_child(broken_pipe);
        let mut write_err = SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new());
        write_err.stdin_plan = SimStdinPlan::WriteError("disk full".to_owned());
        control.push_child(write_err);
        let mut init_err = SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new());
        init_err.stdin_plan = SimStdinPlan::InitError("stdin init".to_owned());
        control.push_child(init_err);
        let mut stream_err =
            SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new());
        stream_err.stdout_plan = SimOutputPlan::StreamError("stdout read".to_owned());
        control.push_child(stream_err);
        let mut out_init_err =
            SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new());
        out_init_err.stderr_plan = SimOutputPlan::InitError("stderr init".to_owned());
        control.push_child(out_init_err);
        control.push_spawn_error("enoent");

        let mut runner = StdProcessRunner::with_clock_and_control(clock, control);
        let spec_nonempty = sample_spec("prompt")?;
        let spec_empty = sample_spec("")?;

        assert_eq!(
            runner.run(&spec_nonempty),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "a", "")
                .with_stdin_delivery(StdinDeliveryState::Delivered))
        );
        assert_eq!(
            runner.run(&spec_nonempty),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "b", "")
                .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly))
        );
        assert!(matches!(
            runner.run(&spec_nonempty),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("disk full")
        ));
        assert!(matches!(
            runner.run(&spec_empty),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("stdin init")
        ));
        assert!(matches!(
            runner.run(&spec_empty),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("stdout read")
        ));
        assert!(matches!(
            runner.run(&spec_empty),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("stderr init")
        ));
        assert!(matches!(
            runner.run(&spec_empty),
            Err(ProcessError::SpawnFailed { ref detail, .. }) if detail.contains("enoent")
        ));
        assert!(matches!(
            runner.run(&spec_empty),
            Err(ProcessError::SpawnFailed { ref detail, .. })
                if detail.contains("no scripted child remaining")
        ));
        assert_eq!(runner.control().recorded_specs().len(), 8);
        assert_eq!(runner.control().recorded_env_policies().len(), 8);
        assert_eq!(runner.control().recorded_env_policies()[0], ChildEnvPolicy::minimal());

        // Also cover direct ProcessControlPort::start_stdin with empty stdin.
        let mut direct = SimProcessControlPort::new();
        direct.push_child(SimChildScript::completed(ProcessExit::SUCCESS, Vec::new(), Vec::new()));
        let mut child = direct
            .spawn_child(&spec_empty, &ChildEnvPolicy::minimal())
            .map_err(|err| err.to_string())?;
        assert!(
            direct.start_stdin(&mut child, &spec_empty.stdin).map_err(|e| e.to_string())?.is_none()
        );
        Ok(())
    }

    #[test]
    fn models_setsid_escape_under_full_containment_and_process_group_only() -> Result<(), String> {
        use std::collections::VecDeque;

        use symbiote_adapter_cli::{
            ConfirmedTermination, ContainmentTier, ManagedChildPort as _, ProcessControlPort as _,
            ProcessSpawner as _, SessionEscapeStatus, SpawnedProcess as _, TerminationProofBasis,
        };

        use super::super::SimSetsidBehavior;

        let program = ProgramName::try_new("codex".to_owned()).map_err(|e| e.to_string())?;
        let spec = CommandSpec {
            program,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };

        // 1. FullContainment terminates setsid escapee -> CgroupV2Empty + Contained + 0 survivors.
        let mut full_ctrl =
            SimProcessControlPort::new().with_containment_tier(ContainmentTier::FullContainment);
        assert_eq!(full_ctrl.containment_tier(), ContainmentTier::FullContainment);
        let mut full_script = SimChildScript::running()
            .with_containment_tier(ContainmentTier::FullContainment)
            .with_setsid_escapee();
        assert_eq!(full_script.setsid_behavior, SimSetsidBehavior::EscapesViaSetsid);
        full_script.finalize_outcomes =
            VecDeque::from([Err("transient leaf busy".to_owned()), Ok(())]);
        full_ctrl.push_child(full_script);

        // Also test direct ManagedChildPort observation before kill under FullContainment.
        let mut direct_full =
            SimProcessControlPort::new().with_containment_tier(ContainmentTier::FullContainment);
        direct_full.push_child(
            SimChildScript::running()
                .with_containment_tier(ContainmentTier::FullContainment)
                .with_setsid_escapee(),
        );
        let raw_full = direct_full
            .spawn_child(&spec, &ChildEnvPolicy::minimal())
            .map_err(|e| e.to_string())?;
        assert_eq!(raw_full.containment_tier(), ContainmentTier::FullContainment);
        assert_eq!(raw_full.session_escape_status(), SessionEscapeStatus::EscapeDetected);
        assert_eq!(direct_full.surviving_escaped_descendants(), 1);

        let mut full_runner =
            StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), full_ctrl);
        let mut h_full = full_runner.spawn(&spec).map_err(|e| e.to_string())?;
        assert_eq!(full_runner.control().surviving_escaped_descendants(), 1);
        assert!(h_full.kill().is_err());
        assert_eq!(h_full.kill(), Ok(()));
        let w_full = h_full.poll_stop_status().termination();
        assert_eq!(
            w_full.map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::CgroupV2Empty)
        );
        assert_eq!(
            w_full.map(ConfirmedTermination::containment_tier),
            Some(ContainmentTier::FullContainment)
        );
        assert_eq!(
            w_full.map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::Contained)
        );
        assert_eq!(full_runner.control().full_containment_kills(), 1);
        assert_eq!(full_runner.control().surviving_escaped_descendants(), 0);
        assert_eq!(full_runner.control().finalize_calls(), 2);

        // 2. ProcessGroupOnly leaves setsid escapee alive -> EscapeDetected (never Contained)
        //    and reports UnverifiedProcessGroupOnly for same-group children.
        let mut pg_ctrl = SimProcessControlPort::new();
        assert_eq!(pg_ctrl.containment_tier(), ContainmentTier::ProcessGroupOnly);
        pg_ctrl.push_child(SimChildScript::running().with_setsid_escapee());
        pg_ctrl.push_child(SimChildScript::running());
        let mut pg_runner =
            StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), pg_ctrl);

        let mut h_esc = pg_runner.spawn(&spec).map_err(|e| e.to_string())?;
        assert_eq!(h_esc.kill(), Ok(()));
        let w_esc = h_esc.poll_stop_status().termination();
        assert_eq!(
            w_esc.map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::LeaderAndGroupReaped)
        );
        assert_eq!(
            w_esc.map(ConfirmedTermination::containment_tier),
            Some(ContainmentTier::ProcessGroupOnly)
        );
        assert_eq!(
            w_esc.map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::EscapeDetected)
        );
        assert_eq!(pg_runner.control().surviving_escaped_descendants(), 1);
        assert_eq!(pg_runner.control().full_containment_kills(), 0);

        let mut h_same = pg_runner.spawn(&spec).map_err(|e| e.to_string())?;
        assert_eq!(h_same.kill(), Ok(()));
        let w_same = h_same.poll_stop_status().termination();
        assert_eq!(
            w_same.map(ConfirmedTermination::containment_tier),
            Some(ContainmentTier::ProcessGroupOnly)
        );
        assert_eq!(
            w_same.map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::UnverifiedProcessGroupOnly)
        );
        Ok(())
    }

    #[test]
    fn clones_share_fifo_script_queue_and_recorded_invocations() -> Result<(), String> {
        let mut original = SimProcessControlPort::new();
        original.push_child(SimChildScript::completed(
            ProcessExit::SUCCESS,
            b"first".to_vec(),
            Vec::new(),
        ));
        original.push_child(SimChildScript::completed(
            ProcessExit::SUCCESS,
            b"second".to_vec(),
            Vec::new(),
        ));

        let mut cloned = original.clone();
        cloned.push_child(SimChildScript::completed(
            ProcessExit::SUCCESS,
            b"third".to_vec(),
            Vec::new(),
        ));

        let mut runner_a =
            StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), original.clone());
        let mut runner_b =
            StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), cloned);
        let spec_a = sample_spec("from-a")?;
        let spec_b = sample_spec("from-b")?;

        assert_eq!(runner_a.run(&spec_a).map(|o| o.stdout), Ok("first".to_owned()));
        assert_eq!(runner_b.run(&spec_b).map(|o| o.stdout), Ok("second".to_owned()));
        assert_eq!(runner_a.run(&spec_a).map(|o| o.stdout), Ok("third".to_owned()));
        assert!(matches!(
            runner_b.run(&spec_b),
            Err(ProcessError::SpawnFailed { ref detail, .. })
                if detail.contains("no scripted child remaining")
        ));

        assert_eq!(original.spawn_count(), 4);
        assert_eq!(original.recorded_specs().len(), 4);
        assert_eq!(runner_b.control().recorded_specs().len(), 4);
        assert_eq!(original.recorded_env_policies().len(), 4);
        assert_eq!(runner_b.control().recorded_env_policies().len(), 4);
        Ok(())
    }
}

#[cfg(feature = "adapters")]
mod sim_cgroup_v2_fs {
    use core::num::NonZeroU32;
    use std::io;
    use std::path::Path;

    use symbiote_adapter_cli::{
        CgroupControlFile, CgroupLeafName, CgroupProcsState, CgroupV2Error, CgroupV2Fs as _,
        CgroupV2Leaf, CgroupV2Root, is_delegated_cgroup_v2_root_ready,
    };

    use super::super::SimCgroupV2Fs;

    #[test]
    fn models_delegated_leaf_kill_descendant_cleanup_and_unsupported_kill_control() {
        let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
            return;
        };
        let Ok(name) = CgroupLeafName::try_new("sim-leaf-1") else {
            return;
        };
        let Some(leader_pid) = NonZeroU32::new(100) else {
            return;
        };
        let Some(setsid_pid) = NonZeroU32::new(200) else {
            return;
        };

        let unsupported = SimCgroupV2Fs::without_kill_control();
        assert!(!is_delegated_cgroup_v2_root_ready(&root, &unsupported));
        assert!(matches!(
            CgroupV2Leaf::prepare(&root, &name, unsupported.clone()),
            Err(CgroupV2Error::KillControlUnsupported { .. })
        ));
        assert_eq!(unsupported.leaf_count(), 0);
        let manual_dir = Path::new("/sys/fs/cgroup/symbiote/manual");
        assert!(unsupported.create_leaf_dir(manual_dir).is_ok());
        assert!(matches!(
            unsupported.write_control_file(manual_dir, CgroupControlFile::Kill, b"1\n"),
            Err(err) if err.kind() == io::ErrorKind::Unsupported
        ));

        let fs = SimCgroupV2Fs::default();
        assert!(is_delegated_cgroup_v2_root_ready(&root, &fs));
        assert!(!fs.add_descendant_pid(Path::new("/sys/fs/cgroup/missing"), setsid_pid));
        assert!(
            fs.read_control_file(Path::new("/sys/fs/cgroup/missing"), CgroupControlFile::Procs)
                .is_err()
        );
        assert!(
            fs.read_control_file(Path::new("/sys/fs/cgroup/missing"), CgroupControlFile::Kill)
                .is_err()
        );
        assert!(
            fs.write_control_file(
                Path::new("/sys/fs/cgroup/missing"),
                CgroupControlFile::Procs,
                b"1\n"
            )
            .is_err()
        );
        assert!(fs.remove_leaf_dir(Path::new("/sys/fs/cgroup/missing")).is_err());

        let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) else {
            return;
        };
        assert!(fs.create_leaf_dir(leaf.leaf_dir()).is_err());
        assert!(matches!(
            fs.write_control_file(leaf.leaf_dir(), CgroupControlFile::Procs, &[0xFF]),
            Err(err) if err.kind() == io::ErrorKind::InvalidData
        ));
        assert!(matches!(
            fs.write_control_file(leaf.leaf_dir(), CgroupControlFile::Procs, b"not-a-pid"),
            Err(err) if err.kind() == io::ErrorKind::InvalidInput
        ));
        assert_eq!(fs.leaf_count(), 1);
        assert_eq!(leaf.attach_pid(leader_pid), Ok(()));
        assert!(fs.add_descendant_pid(leaf.leaf_dir(), setsid_pid));
        assert_eq!(fs.total_live_pids(), 2);
        assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
        assert!(matches!(leaf.cleanup_leaf(), Err(CgroupV2Error::CleanupFailed { .. })));

        assert_eq!(leaf.kill_cgroup(), Ok(()));
        assert_eq!(fs.kill_writes(), 1);
        assert_eq!(fs.total_live_pids(), 0);
        assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
        assert_eq!(leaf.cleanup_leaf(), Ok(()));
        assert_eq!(fs.leaf_count(), 0);
    }
}

mod sim_soft_limit_observer {
    use symbiote_runtime::{
        BoundedResourceKind, SoftLimitCrossing, SoftLimitObserver, observe_resource_soft_limit,
    };

    use crate::SimSoftLimitObserver;

    #[test]
    fn records_deterministically_across_bounded_resources() {
        let mut obs = SimSoftLimitObserver::new();
        assert!(obs.is_empty());
        assert_eq!(obs.len(), 0);
        assert_eq!(obs.get(BoundedResourceKind::TransitionOutputs), None);
        assert_eq!(obs.crossings(), Vec::new());

        observe_resource_soft_limit(&mut obs, BoundedResourceKind::TransitionOutputs, 33);
        assert!(!obs.is_empty());
        assert_eq!(obs.len(), 1);
        assert_eq!(
            obs.get(BoundedResourceKind::TransitionOutputs).map(SoftLimitCrossing::observed),
            Some(33)
        );
        if let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::ContextTotalBytes, 1_048_577)
        {
            obs.observe_soft_limit(c);
        }
        assert_eq!(obs.len(), 2);
        assert_eq!(obs.crossings().len(), 2);
    }
}
