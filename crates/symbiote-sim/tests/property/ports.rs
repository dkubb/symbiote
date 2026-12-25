use core::num::NonZeroU32;
use core::time::Duration;
use std::path::PathBuf;
use std::sync::Arc;

use proptest::prelude::*;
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
    DrainWaitKind, DrainWaitPort as _, ManualClock, MonotonicInstant, RuntimeEnv as _,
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
        session_id: symbiote_kernel::SessionId::const_new::<1>(),
        scope: ROOT_SCOPE_ID,
        revision: RevisionId::const_new::<1>(),
        transition: TransitionId::const_new::<1>(),
        capability: CapabilityId::const_new::<1>(),
        causal_depth: CausalDepth::ZERO,
    }
}

mod sim_drain_wait_port {
    use super::*;

    mod drain_wait_port {
        use super::*;

        proptest! {
            #[test]
            fn advances_shared_clock_and_tracks_wait_totals_deterministically(
                initial_ms in 0u64..100_000,
                blocked_ms in 0u64..5_000,
                drain_ms in 0u64..5_000,
                orphan_ms in 0u64..5_000,
            ) {
                let clock = Arc::new(ManualClock::at(MonotonicInstant::from_millis(initial_ms)));
                let port = SimDrainWaitPort::with_clock(Arc::clone(&clock));
                let standalone = SimDrainWaitPort::new();
                prop_assert_eq!(standalone.clock().now(), MonotonicInstant::ZERO);
                port.wait(DrainWaitKind::BlockedPoll, Duration::from_millis(blocked_ms));
                port.wait(DrainWaitKind::WorkerDrain, Duration::from_millis(drain_ms));
                port.wait(DrainWaitKind::OrphanCleanup, Duration::from_millis(orphan_ms));
                let expected = blocked_ms + drain_ms + orphan_ms;
                prop_assert_eq!(port.wait_count(DrainWaitKind::BlockedPoll), 1);
                prop_assert_eq!(port.wait_count(DrainWaitKind::WorkerDrain), 1);
                prop_assert_eq!(port.wait_count(DrainWaitKind::OrphanCleanup), 1);
                prop_assert_eq!(port.total_wait_count(), 3);
                prop_assert_eq!(port.total_waited_millis(), expected);
                prop_assert_eq!(clock.now().as_millis(), initial_ms + expected);
            }
        }
    }
}

mod sim_temp_id_port {
    use super::*;

    mod temp_id_port {
        use super::*;

        proptest! {
            #[test]
            fn yields_deterministic_temp_dir_owner_seq_and_nonces(
                owner_offset in 0u32..100_000,
                initial_seq in any::<u64>(),
                nonce_base in any::<u64>(),
                attempt in any::<u64>(),
            ) {
                let owner = NonZeroU32::MIN.saturating_add(owner_offset);
                let port = SimTempIdPort::new("sim-tmp", owner)
                    .with_initial_seq(initial_seq)
                    .with_nonce_base(nonce_base);
                prop_assert_eq!(port.temp_dir(), PathBuf::from("sim-tmp"));
                prop_assert_eq!(port.owner_id(), owner);
                prop_assert_eq!(port.next_seq(), initial_seq);
                prop_assert_eq!(port.next_seq(), initial_seq.wrapping_add(1));
                prop_assert_eq!(port.next_nonce(attempt), nonce_base.wrapping_add(attempt));
            }
        }
    }
}

mod sim_clock {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn always_starts_at_zero_before_any_advance(delta_ms in 0u64..100_000) {
                let clock = SimClock::new();
                prop_assert_eq!(clock.now(), MonotonicInstant::ZERO);
                prop_assert_eq!(clock.now_epoch_millis(), EpochMillis::ZERO);
                let after = clock.advance(Duration::from_millis(delta_ms));
                prop_assert_eq!(after.as_millis(), delta_ms);
            }
        }
    }

    mod with_origin {
        use super::*;

        proptest! {
            #[test]
            fn preserves_initial_and_origin_offset(
                initial in 0u64..1_000_000,
                origin in 0u64..1_000_000,
            ) {
                let clock = SimClock::with_origin(
                    MonotonicInstant::from_millis(initial),
                    EpochMillis::from_millis(origin),
                );
                prop_assert_eq!(clock.now().as_millis(), initial);
                prop_assert_eq!(clock.now_epoch_millis().as_millis(), origin + initial);
            }
        }
    }

    mod advance {
        use super::*;

        proptest! {
            #[test]
            fn advances_monotonically_by_requested_millis(
                initial in 0u64..1_000_000,
                delta in 0u64..100_000,
            ) {
                let clock = SimClock::with_origin(
                    MonotonicInstant::from_millis(initial),
                    EpochMillis::ZERO,
                );
                let after = clock.advance(Duration::from_millis(delta));
                prop_assert_eq!(after.as_millis(), initial + delta);
                prop_assert_eq!(clock.now(), after);
            }
        }
    }

    mod clock_port {
        use super::*;

        mod now {
            use super::*;

            proptest! {
                #[test]
                fn reflects_initial_plus_all_advances(
                    initial in 0u64..1_000_000,
                    adv_ms in 0u64..100_000,
                ) {
                    let clock = SimClock::with_origin(
                        MonotonicInstant::from_millis(initial),
                        EpochMillis::ZERO,
                    );
                    prop_assert_eq!(clock.now().as_millis(), initial);
                    let _ = clock.advance(Duration::from_millis(adv_ms));
                    prop_assert_eq!(clock.now().as_millis(), initial + adv_ms);
                }
            }
        }

        mod now_epoch_millis {
            use super::*;

            proptest! {
                #[test]
                fn equals_origin_plus_current_monotonic_millis(
                    initial in 0u64..1_000_000,
                    origin in 0u64..1_000_000,
                    adv_ms in 0u64..100_000,
                ) {
                    let clock = SimClock::with_origin(
                        MonotonicInstant::from_millis(initial),
                        EpochMillis::from_millis(origin),
                    );
                    let _ = clock.advance(Duration::from_millis(adv_ms));
                    prop_assert_eq!(
                        clock.now_epoch_millis().as_millis(),
                        origin + initial + adv_ms
                    );
                }
            }
        }

        mod sleep {
            use super::*;

            proptest! {
                #[test]
                fn accumulates_virtual_sleep_duration_without_blocking(
                    initial in 0u64..1_000_000,
                    origin in 0u64..1_000_000,
                    sleep_ms in 0u64..100_000,
                ) {
                    let clock = SimClock::with_origin(
                        MonotonicInstant::from_millis(initial),
                        EpochMillis::from_millis(origin),
                    );
                    clock.sleep(Duration::from_millis(sleep_ms));
                    prop_assert_eq!(clock.now().as_millis(), initial + sleep_ms);
                    prop_assert_eq!(
                        clock.now_epoch_millis().as_millis(),
                        origin + initial + sleep_ms
                    );
                }
            }
        }
    }
}

mod sim_env {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn initializes_identical_fresh_envs(steps in 1usize..=8) {
                let mut a = SimEnv::new();
                let mut b = SimEnv::new();
                prop_assert_eq!(&a, &b);
                for _ in 0..steps {
                    prop_assert_eq!(a.next_job_id(), b.next_job_id());
                }
            }
        }
    }

    mod runtime_env {
        use super::*;

        mod next_event_id {
            use super::*;

            proptest! {
                #[test]
                fn allocates_strictly_increasing_event_ids_per_producer(
                    producer_raw in 1u16..=100,
                    count in 1usize..=8,
                ) {
                    let Some(producer) = ProducerId::try_from_u16(producer_raw) else {
                        return Err(TestCaseError::fail("valid producer id"));
                    };
                    let mut env = SimEnv::new();
                    let mut prev_seq = 0u64;
                    for _ in 0..count {
                        let Ok(ev) = env.next_event_id(producer) else {
                            return Err(TestCaseError::fail("expected event id"));
                        };
                        prop_assert_eq!(*ev.producer(), producer_raw);
                        prop_assert_eq!(*ev.seq(), prev_seq + 1);
                        prev_seq = *ev.seq();
                    }
                }
            }
        }

        mod next_job_id {
            use super::*;

            proptest! {
                #[test]
                fn allocates_strictly_increasing_job_ids(count in 1usize..=8) {
                    let mut env = SimEnv::new();
                    let mut prev = 0u64;
                    for _ in 0..count {
                        let Ok(job) = env.next_job_id() else {
                            return Err(TestCaseError::fail("expected job id"));
                        };
                        prop_assert_eq!(job.as_u64(), prev + 1);
                        prev = job.as_u64();
                    }
                }
            }
        }

        mod next_scope_id {
            use super::*;

            proptest! {
                #[test]
                fn allocates_strictly_increasing_scope_ids(count in 1usize..=8) {
                    let mut env = SimEnv::new();
                    let mut prev = 1u64;
                    for _ in 0..count {
                        let Ok(scope) = env.next_scope_id() else {
                            return Err(TestCaseError::fail("expected scope id"));
                        };
                        prop_assert_eq!(scope.as_u64(), prev + 1);
                        prev = scope.as_u64();
                    }
                }
            }
        }

        mod next_revision_id {
            use super::*;

            proptest! {
                #[test]
                fn allocates_strictly_increasing_revision_ids(count in 1usize..=8) {
                    let mut env = SimEnv::new();
                    let mut prev = 1u64;
                    for _ in 0..count {
                        let Ok(rev) = env.next_revision_id() else {
                            return Err(TestCaseError::fail("expected revision id"));
                        };
                        prop_assert_eq!(rev.as_u64(), prev + 1);
                        prev = rev.as_u64();
                    }
                }
            }
        }

        mod diagnostic_timestamp {
            use super::*;

            proptest! {
                #[test]
                fn increases_monotonically_with_allocations(count in 1usize..=8) {
                    let mut env = SimEnv::new();
                    let mut last = env.diagnostic_timestamp();
                    for _ in 0..count {
                        prop_assert!(env.next_job_id().is_ok());
                        let current = env.diagnostic_timestamp();
                        prop_assert!(current > last);
                        last = current;
                    }
                }
            }
        }

        mod advance_past_state {
            use super::*;

            proptest! {
                #[test]
                fn skips_past_arbitrary_replayed_job_scope_and_event_ids(
                    ev_base in 1u64..=10_000,
                    job_raw in 2u64..=10_000,
                    scope_raw in 2u64..=10_000,
                ) {
                    let Ok(inner) = sequence(vec![CapabilityId::const_new::<2>()]) else {
                        return Err(TestCaseError::fail("valid inner workflow"));
                    };
                    let Ok(wf) = composite_step(inner) else {
                        return Err(TestCaseError::fail("valid composite workflow"));
                    };
                    let Ok(ev_start) = EventId::try_new(1, ev_base) else {
                        return Err(TestCaseError::fail("valid start event"));
                    };
                    let Ok(ev_enter) = EventId::try_new(1, ev_base + 1) else {
                        return Err(TestCaseError::fail("valid enter event"));
                    };
                    let Ok(ev_job) = EventId::try_new(1, ev_base + 2) else {
                        return Err(TestCaseError::fail("valid job event"));
                    };
                    let Some(job_id) = JobId::try_from_u64(job_raw) else {
                        return Err(TestCaseError::fail("valid job id"));
                    };
                    let Some(child_scope) = ScopeInstanceId::try_from_u64(scope_raw) else {
                        return Err(TestCaseError::fail("valid scope id"));
                    };
                    let mut state = ExecutionState::new();
                    let Ok(a1) = state.apply(Proposal::new(
                        ev_start,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    )) else {
                        return Err(TestCaseError::fail("start session failed"));
                    };
                    drop(a1);
                    let Ok(a2) = state.apply(Proposal::new(
                        ev_enter,
                        Command::EnterComposite {
                            parent_scope: ROOT_SCOPE_ID,
                            child_scope,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                            entry_context_id: ContextId::const_new::<1>(),
                        },
                    )) else {
                        return Err(TestCaseError::fail("enter composite failed"));
                    };
                    drop(a2);
                    let Ok(a3) = state.apply(Proposal::new(
                        ev_job,
                        Command::CreateJob {
                            scope: child_scope,
                            job: job_id,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    )) else {
                        return Err(TestCaseError::fail("create job failed"));
                    };
                    drop(a3);

                    let mut env = SimEnv::new();
                    env.advance_past_state(&state.view());
                    let Ok(next_job) = env.next_job_id() else {
                        return Err(TestCaseError::fail("next job id failed"));
                    };
                    let Ok(next_scope) = env.next_scope_id() else {
                        return Err(TestCaseError::fail("next scope id failed"));
                    };
                    let Ok(next_ev) = env.next_event_id(ProducerId::const_new::<1>()) else {
                        return Err(TestCaseError::fail("next event id failed"));
                    };
                    prop_assert_eq!(next_job.as_u64(), job_raw + 1);
                    prop_assert_eq!(next_scope.as_u64(), scope_raw + 1);
                    prop_assert_eq!(*next_ev.seq(), ev_base + 3);
                }
            }
        }
    }
}

mod sim_context_store_sink {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn initializes_empty_with_configured_seed_and_fault_schedule(
                seed in any::<u64>(),
                pct_raw in 0u8..=100,
            ) {
                let Ok(pct) = Percent::try_new(pct_raw) else {
                    return Err(TestCaseError::fail("valid percent"));
                };
                let mut sink = SimContextStoreSink::<String>::new(SimSeed::new(seed), pct);
                prop_assert_eq!(sink.persisted_count(), 0);
                let mut expected_rng = SimRng::new(SimSeed::new(seed));
                let mut expected_count = 0usize;
                for offset in 1u64..=8 {
                    let Some(id) = ContextId::try_from_u64(offset) else {
                        return Err(TestCaseError::fail("valid context id"));
                    };
                    let Ok(ctx) = Context::try_new(vec![format!("init-{offset}")]) else {
                        return Err(TestCaseError::fail("valid context"));
                    };
                    let should_fail = expected_rng.chance_percent(pct.as_u8());
                    prop_assert_eq!(sink.persist_context(id, &ctx).is_err(), should_fail);
                    if !should_fail {
                        expected_count += 1;
                    }
                }
                prop_assert_eq!(sink.persisted_count(), expected_count);
            }
        }
    }

    mod persisted_count {
        use super::*;

        proptest! {
            #[test]
            fn equals_number_of_distinct_persisted_bindings(
                seed in any::<u64>(),
                count in 0u64..=6,
            ) {
                let mut sink = SimContextStoreSink::new(SimSeed::new(seed), Percent::ZERO);
                for idx in 1..=count {
                    let Some(id) = ContextId::try_from_u64(idx) else {
                        return Err(TestCaseError::fail("valid context id"));
                    };
                    let Ok(ctx) = Context::try_new(vec![format!("ctx-{idx}")]) else {
                        return Err(TestCaseError::fail("valid context"));
                    };
                    prop_assert_eq!(sink.persist_context(id, &ctx), Ok(()));
                }
                prop_assert_eq!(sink.persisted_count(), usize::try_from(count).unwrap_or(0));
            }
        }
    }

    mod context_store_sink {
        use super::*;

        mod persist_context {
            use super::*;

            proptest! {
                #[test]
                fn enforces_uniqueness_and_deterministic_seeded_intermediate_faults(
                    seed in any::<u64>(),
                    id_raw in 1u64..=10_000,
                    item in "[a-z0-9]{1,16}",
                    pct_raw in 1u8..=99,
                ) {
                    let Some(id_a) = ContextId::try_from_u64(id_raw) else {
                        return Err(TestCaseError::fail("valid context id a"));
                    };
                    let Some(id_b) = ContextId::try_from_u64(id_raw + 1) else {
                        return Err(TestCaseError::fail("valid context id b"));
                    };
                    let Some(id_c) = ContextId::try_from_u64(id_raw + 2) else {
                        return Err(TestCaseError::fail("valid context id c"));
                    };
                    let Ok(ctx_a) = Context::try_new(vec![format!("a-{item}")]) else {
                        return Err(TestCaseError::fail("valid context a"));
                    };
                    let Ok(ctx_b) = Context::try_new(vec![format!("b-{item}")]) else {
                        return Err(TestCaseError::fail("valid context b"));
                    };
                    let mut clean = SimContextStoreSink::new(SimSeed::new(seed), Percent::ZERO);
                    prop_assert_eq!(clean.persist_context(id_a, &ctx_a), Ok(()));
                    prop_assert!(clean.persist_context(id_a, &ctx_a).is_err());
                    // Different value under an existing ID must fail the ID guard independently.
                    prop_assert!(clean.persist_context(id_a, &ctx_b).is_err());
                    prop_assert!(clean.persist_context(id_b, &ctx_a).is_err());
                    prop_assert_eq!(clean.persist_context(id_b, &ctx_b), Ok(()));
                    prop_assert!(clean.persist_context(id_c, &ctx_b).is_err());
                    prop_assert_eq!(clean.persisted_count(), 2);
                    prop_assert_eq!(clean.ensure_persisted(id_a, &ctx_a), Ok(()));
                    prop_assert_eq!(clean.ensure_persisted(id_b, &ctx_b), Ok(()));

                    let Ok(pct) = Percent::try_new(pct_raw) else {
                        return Err(TestCaseError::fail("valid intermediate percent"));
                    };
                    let mut seeded = SimContextStoreSink::new(SimSeed::new(seed), pct);
                    let mut expected_rng = SimRng::new(SimSeed::new(seed));
                    let mut expected_count = 0usize;
                    for offset in 0u64..8 {
                        let Some(step_id) = ContextId::try_from_u64(id_raw + 100 + offset) else {
                            return Err(TestCaseError::fail("valid step id"));
                        };
                        let Ok(step_ctx) =
                            Context::try_new(vec![format!("step-{offset}-{item}")])
                        else {
                            return Err(TestCaseError::fail("valid step context"));
                        };
                        let should_fail = expected_rng.chance_percent(pct.as_u8());
                        let outcome = seeded.persist_context(step_id, &step_ctx);
                        prop_assert_eq!(outcome.is_err(), should_fail);
                        if !should_fail {
                            expected_count += 1;
                        }
                    }
                    prop_assert_eq!(seeded.persisted_count(), expected_count);
                }
            }
        }

        mod ensure_persisted {
            use super::*;

            proptest! {
                #[test]
                fn accepts_exact_match_and_rejects_missing_or_mismatched_bindings(
                    seed in any::<u64>(),
                    id_raw in 1u64..=10_000,
                    item in "[a-z0-9]{1,16}",
                ) {
                    let Some(id_a) = ContextId::try_from_u64(id_raw) else {
                        return Err(TestCaseError::fail("valid context id a"));
                    };
                    let Some(id_b) = ContextId::try_from_u64(id_raw + 1) else {
                        return Err(TestCaseError::fail("valid context id b"));
                    };
                    let Ok(ctx_a) = Context::try_new(vec![format!("a-{item}")]) else {
                        return Err(TestCaseError::fail("valid context a"));
                    };
                    let Ok(ctx_b) = Context::try_new(vec![format!("b-{item}")]) else {
                        return Err(TestCaseError::fail("valid context b"));
                    };
                    let mut sink = SimContextStoreSink::new(SimSeed::new(seed), Percent::ZERO);
                    prop_assert!(sink.ensure_persisted(id_a, &ctx_a).is_err());
                    prop_assert_eq!(sink.persist_context(id_a, &ctx_a), Ok(()));
                    prop_assert_eq!(sink.ensure_persisted(id_a, &ctx_a), Ok(()));
                    prop_assert!(sink.ensure_persisted(id_a, &ctx_b).is_err());
                    prop_assert!(sink.ensure_persisted(id_b, &ctx_a).is_err());
                }
            }
        }
    }
}

mod sim_artifact_store {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn initializes_deterministic_store_with_configured_seed_and_fault_schedule(
                seed in any::<u64>(),
                pct_raw in 0u8..=100,
            ) {
                let Ok(pct) = Percent::try_new(pct_raw) else {
                    return Err(TestCaseError::fail("valid percent"));
                };
                let mut a = SimArtifactStore::new(SimSeed::new(seed), pct);
                let b = SimArtifactStore::new(SimSeed::new(seed), pct);
                prop_assert_eq!(&a, &b);
                let mut expected_rng = SimRng::new(SimSeed::new(seed));
                for step in 0u8..8 {
                    let should_fail = expected_rng.chance_percent(pct.as_u8());
                    let outcome = a.put(&[step]);
                    prop_assert_eq!(outcome.is_err(), should_fail);
                    if let Ok(digest) = outcome {
                        prop_assert_eq!(
                            a.get(&digest),
                            ArtifactLookup::Available(vec![step])
                        );
                    }
                }
            }
        }
    }

    mod set_status_override {
        use super::*;

        proptest! {
            #[test]
            fn forces_lookup_to_return_overridden_status(
                seed in any::<u64>(),
                bytes in prop::collection::vec(any::<u8>(), 0..=32),
            ) {
                let mut store = SimArtifactStore::new(SimSeed::new(seed), Percent::ZERO);
                let Ok(digest) = store.put(&bytes) else {
                    return Err(TestCaseError::fail("zero-fault put failed"));
                };
                store.set_status_override(digest.clone(), ArtifactStatus::Invalid);
                prop_assert_eq!(
                    store.get(&digest),
                    ArtifactLookup::Unavailable(ArtifactStatus::Invalid)
                );
            }
        }
    }

    mod artifact_store {
        use super::*;

        mod put {
            use super::*;

            proptest! {
                #[test]
                fn matches_seeded_intermediate_fault_schedule_and_stores_successes(
                    seed in any::<u64>(),
                    bytes in prop::collection::vec(any::<u8>(), 0..=32),
                    pct_raw in 1u8..=99,
                ) {
                    let Ok(pct) = Percent::try_new(pct_raw) else {
                        return Err(TestCaseError::fail("valid intermediate percent"));
                    };
                    let mut seeded = SimArtifactStore::new(SimSeed::new(seed), pct);
                    let mut expected_rng = SimRng::new(SimSeed::new(seed));
                    for step in 0u8..8 {
                        let mut payload = bytes.clone();
                        payload.push(step);
                        let should_fail = expected_rng.chance_percent(pct.as_u8());
                        let outcome = seeded.put(&payload);
                        prop_assert_eq!(outcome.is_err(), should_fail);
                        if let Ok(digest) = outcome {
                            prop_assert_eq!(
                                seeded.get(&digest),
                                ArtifactLookup::Available(payload)
                            );
                        }
                    }
                }
            }
        }

        mod get {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_stored_payloads_and_reports_missing_on_empty_store(
                    seed in any::<u64>(),
                    bytes in prop::collection::vec(any::<u8>(), 0..=64),
                ) {
                    let mut store = SimArtifactStore::new(SimSeed::new(seed), Percent::ZERO);
                    let Ok(digest) = store.put(&bytes) else {
                        return Err(TestCaseError::fail("zero-fault put must succeed"));
                    };
                    prop_assert_eq!(store.get(&digest), ArtifactLookup::Available(bytes));
                    let empty = SimArtifactStore::new(SimSeed::new(seed), Percent::ZERO);
                    prop_assert_eq!(
                        empty.get(&digest),
                        ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                    );
                }
            }
        }
    }
}

mod sim_ranker {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn distinguishes_different_seeds_and_equates_identical_seeds(seed in any::<u64>()) {
                let a = SimRanker::new(SimSeed::new(seed));
                let b = SimRanker::new(SimSeed::new(seed));
                let c = SimRanker::new(SimSeed::new(seed.wrapping_add(1)));
                prop_assert_eq!(a, b);
                prop_assert_ne!(a, c);
            }
        }
    }

    mod ranker {
        use super::*;

        mod rank {
            use super::*;

            proptest! {
                #[test]
                fn produces_deterministic_bijective_keys_across_jobs_and_seeds(
                    seed in any::<u64>(),
                    job_raw in 1u64..=1_000_000,
                ) {
                    let Some(job_id_a) = JobId::try_from_u64(job_raw) else {
                        return Err(TestCaseError::fail("valid job id a"));
                    };
                    let Some(job_id_b) = JobId::try_from_u64(job_raw + 1) else {
                        return Err(TestCaseError::fail("valid job id b"));
                    };
                    let job_a = sample_job(job_id_a);
                    let job_b = sample_job(job_id_b);
                    let a = SimRanker::new(SimSeed::new(seed));
                    let b = SimRanker::new(SimSeed::new(seed));
                    let c = SimRanker::new(SimSeed::new(seed.wrapping_add(1)));
                    prop_assert_eq!(a.rank(&job_a), b.rank(&job_a));
                    prop_assert_ne!(a.rank(&job_a), a.rank(&job_b));
                    prop_assert_ne!(a.rank(&job_a), c.rank(&job_a));
                }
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
    use super::*;

    fn prop_spec(name: &str) -> Result<CommandSpec, TestCaseError> {
        let Ok(program) = ProgramName::try_new(name) else {
            return Err(TestCaseError::fail("valid program"));
        };
        Ok(CommandSpec {
            program,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        })
    }

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn starts_empty_and_returns_no_scripted_response(name in "[a-z]{1,8}") {
                let spec = prop_spec(&name)?;
                let mut runner = SimProcessRunner::new();
                prop_assert_eq!(runner.recorded(), []);
                prop_assert_eq!(runner.run(&spec), Err(ProcessError::NoScriptedResponse));
            }
        }
    }

    mod push_result {
        use super::*;

        proptest! {
            #[test]
            fn preserves_fifo_order_for_outputs_and_errors(
                stdout in "[a-z0-9]{1,16}",
                err_msg in "[a-z0-9]{1,16}",
            ) {
                let spec = prop_spec("codex")?;
                let out = ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new());
                let err = ProcessError::IoFailed(err_msg);
                let mut runner = SimProcessRunner::new();
                runner.push_result(Ok(out.clone()));
                runner.push_result(Err(err.clone()));
                prop_assert_eq!(runner.run(&spec), Ok(out));
                prop_assert_eq!(runner.run(&spec), Err(err));
            }
        }
    }

    mod recorded {
        use super::*;

        proptest! {
            #[test]
            fn captures_every_executed_spec_in_exact_order(
                first in "[a-z]{1,8}",
                second in "[a-z]{1,8}",
            ) {
                let spec_a = prop_spec(&first)?;
                let spec_b = prop_spec(&second)?;
                let mut runner = SimProcessRunner::new();
                drop(runner.run(&spec_a));
                drop(runner.run(&spec_b));
                prop_assert_eq!(runner.recorded(), &[spec_a, spec_b]);
            }
        }
    }

    mod process_runner {
        use super::*;

        mod run {
            use super::*;

            proptest! {
                #[test]
                fn replays_scripted_outcome_and_records_spec(stdout in "[a-z0-9]{1,16}") {
                    let spec = prop_spec("codex")?;
                    let out = ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new());
                    let mut runner = SimProcessRunner::new();
                    runner.push_result(Ok(out.clone()));
                    prop_assert_eq!(runner.run(&spec), Ok(out));
                    prop_assert_eq!(runner.recorded(), &[spec]);
                }
            }
        }

        mod prepare_threaded {
            use super::*;

            proptest! {
                #[test]
                fn dispatches_distinct_queued_outcomes_in_order(
                    stdout in "[a-z0-9]{1,16}",
                    err_msg in "[a-z0-9]{1,16}",
                ) {
                    let spec_a = prop_spec("codex")?;
                    let spec_b = prop_spec("agy")?;
                    let expected_out =
                        ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new());
                    let expected_err = ProcessError::IoFailed(err_msg);

                    let mut parent = SimProcessRunner::new();
                    parent.push_result(Ok(expected_out.clone()));
                    parent.push_result(Err(expected_err.clone()));

                    let mut worker_a = parent.prepare_threaded(&spec_a);
                    let mut worker_b = parent.prepare_threaded(&spec_b);
                    prop_assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                    prop_assert_eq!(worker_a.run(&spec_a), Ok(expected_out));
                    prop_assert_eq!(worker_b.run(&spec_b), Err(expected_err));
                }
            }
        }

        mod prepare_threaded_with {
            use super::*;

            proptest! {
                #[test]
                fn advances_parent_queue_and_records_specs(
                    stdout in "[a-z0-9]{1,16}",
                    err_msg in "[a-z0-9]{1,16}",
                ) {
                    let spec_a = prop_spec("codex")?;
                    let spec_b = prop_spec("agy")?;
                    let expected_out =
                        ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new());
                    let expected_err = ProcessError::IoFailed(err_msg);

                    let mut parent = SimProcessRunner::new();
                    parent.push_result(Ok(expected_out.clone()));
                    parent.push_result(Err(expected_err.clone()));

                    let mut worker_a =
                        parent.prepare_threaded_with(&spec_a, SimProcessRunner::new());
                    let mut worker_b =
                        parent.prepare_threaded_with(&spec_b, SimProcessRunner::new());
                    prop_assert_eq!(parent.recorded(), &[spec_a.clone(), spec_b.clone()]);
                    prop_assert_eq!(worker_a.run(&spec_a), Ok(expected_out));
                    prop_assert_eq!(worker_b.run(&spec_b), Err(expected_err));
                }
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
    use super::*;

    fn prop_request(body_text: &str) -> Result<HttpRequest, TestCaseError> {
        let Ok(url) = EndpointUrl::try_new("https://api.example.test/v1/responses".to_owned())
        else {
            return Err(TestCaseError::fail("valid url"));
        };
        let Ok(body) = HttpBody::try_new(body_text.to_owned()) else {
            return Err(TestCaseError::fail("valid body"));
        };
        Ok(HttpRequest {
            url,
            headers: HttpHeaders::empty(),
            body,
            timeout_secs: TimeoutSecs::const_new::<30>(),
        })
    }

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn starts_empty_and_returns_no_scripted_response(tag in "[a-z0-9]{1,8}") {
                let req = prop_request(&format!("{{\"tag\":\"{tag}\"}}"))?;
                let mut transport = SimHttpTransport::new();
                prop_assert_eq!(transport.recorded(), []);
                prop_assert_eq!(
                    transport.post_json(&req),
                    Err(TransportError::NoScriptedResponse)
                );
            }
        }
    }

    mod push_result {
        use super::*;

        proptest! {
            #[test]
            fn preserves_fifo_order_for_responses_and_errors(
                body_out in "[a-z0-9]{1,16}",
                err_msg in "[a-z0-9]{1,16}",
            ) {
                let req = prop_request("{\"ok\":true}")?;
                let body = symbiote_adapter_llm::HttpResponseBody::try_new(body_out)
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                let resp = HttpResponse { status_code: HttpStatusCode::OK, body };
                let err = TransportError::IoFailed(err_msg);
                let mut transport = SimHttpTransport::new();
                transport.push_result(Ok(resp.clone()));
                transport.push_result(Err(err.clone()));
                prop_assert_eq!(transport.post_json(&req), Ok(resp));
                prop_assert_eq!(transport.post_json(&req), Err(err));
            }
        }
    }

    mod recorded {
        use super::*;

        proptest! {
            #[test]
            fn captures_every_posted_request_in_exact_order(
                first in "[a-z0-9]{1,8}",
                second in "[a-z0-9]{1,8}",
            ) {
                let req_a = prop_request(&format!("{{\"a\":\"{first}\"}}"))?;
                let req_b = prop_request(&format!("{{\"b\":\"{second}\"}}"))?;
                let mut transport = SimHttpTransport::new();
                drop(transport.post_json(&req_a));
                drop(transport.post_json(&req_b));
                prop_assert_eq!(transport.recorded(), &[req_a, req_b]);
            }
        }
    }

    mod http_transport {
        use super::*;

        mod post_json {
            use super::*;

            proptest! {
                #[test]
                fn replays_scripted_response_and_records_request(body_out in "[a-z0-9]{1,16}") {
                    let req = prop_request("{\"ok\":true}")?;
                    let body = symbiote_adapter_llm::HttpResponseBody::try_new(body_out)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let resp = HttpResponse { status_code: HttpStatusCode::OK, body };
                    let mut transport = SimHttpTransport::new();
                    transport.push_result(Ok(resp.clone()));
                    prop_assert_eq!(transport.post_json(&req), Ok(resp));
                    prop_assert_eq!(transport.recorded(), &[req]);
                }
            }
        }

        mod prepare_threaded {
            use super::*;

            proptest! {
                #[test]
                fn dispatches_distinct_queued_outcomes_in_order(
                    body_out in "[a-z0-9]{1,16}",
                    err_msg in "[a-z0-9]{1,16}",
                ) {
                    let req_a = prop_request("{\"req\":1}")?;
                    let req_b = prop_request("{\"req\":2}")?;
                    let body = symbiote_adapter_llm::HttpResponseBody::try_new(body_out)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let expected_resp = HttpResponse { status_code: HttpStatusCode::OK, body };
                    let expected_err = TransportError::IoFailed(err_msg);

                    let mut parent = SimHttpTransport::new();
                    parent.push_result(Ok(expected_resp.clone()));
                    parent.push_result(Err(expected_err.clone()));

                    let mut worker_a = parent.prepare_threaded(&req_a);
                    let mut worker_b = parent.prepare_threaded(&req_b);
                    prop_assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                    prop_assert_eq!(worker_a.post_json(&req_a), Ok(expected_resp));
                    prop_assert_eq!(worker_b.post_json(&req_b), Err(expected_err));
                }
            }
        }

        mod prepare_threaded_with {
            use super::*;

            proptest! {
                #[test]
                fn advances_parent_queue_and_records_requests(
                    body_out in "[a-z0-9]{1,16}",
                    err_msg in "[a-z0-9]{1,16}",
                ) {
                    let req_a = prop_request("{\"req\":1}")?;
                    let req_b = prop_request("{\"req\":2}")?;
                    let body = symbiote_adapter_llm::HttpResponseBody::try_new(body_out)
                        .map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let expected_resp = HttpResponse { status_code: HttpStatusCode::OK, body };
                    let expected_err = TransportError::IoFailed(err_msg);

                    let mut parent = SimHttpTransport::new();
                    parent.push_result(Ok(expected_resp.clone()));
                    parent.push_result(Err(expected_err.clone()));

                    let mut worker_a =
                        parent.prepare_threaded_with(&req_a, SimHttpTransport::new());
                    let mut worker_b =
                        parent.prepare_threaded_with(&req_b, SimHttpTransport::new());
                    prop_assert_eq!(parent.recorded(), &[req_a.clone(), req_b.clone()]);
                    prop_assert_eq!(worker_a.post_json(&req_a), Ok(expected_resp));
                    prop_assert_eq!(worker_b.post_json(&req_b), Err(expected_err));
                }
            }
        }
    }
}

#[cfg(feature = "adapters")]
mod sim_child_script {
    use proptest::prelude::*;
    use symbiote_adapter_cli::{ExitCode, ProcessExit};

    use super::super::{SimChildScript, SimOutputPlan};

    proptest! {
        #[test]
        fn completed_preserves_exit_and_stream_payloads(
            code in any::<u8>(),
            stdout in prop::collection::vec(any::<u8>(), 0..=32),
            stderr in prop::collection::vec(any::<u8>(), 0..=32),
        ) {
            let exit = ProcessExit::Exited(ExitCode::new(code));
            let script = SimChildScript::completed(exit, stdout.clone(), stderr.clone());
            prop_assert_eq!(script.try_wait_outcomes.front(), Some(&Ok(Some(exit))));
            prop_assert_eq!(script.stdout_plan, SimOutputPlan::Bytes(stdout));
            prop_assert_eq!(script.stderr_plan, SimOutputPlan::Bytes(stderr));
        }
    }
}

#[cfg(feature = "adapters")]
mod sim_process_control_port {
    use std::sync::Arc;

    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        CommandArgs, CommandSpec, CommandStdin, ProcessExit, ProcessOutput, ProcessRunner as _,
        ProgramName, StdProcessRunner, StdinDeliveryState,
    };

    use super::super::{SimChildScript, SimClock, SimProcessControlPort};

    proptest! {
        #[test]
        fn runs_queued_completed_scripts_in_fifo_order(
            payloads in prop::collection::vec("[a-z0-9]{1,16}", 1..=6),
        ) {
            let clock = Arc::new(SimClock::new());
            let mut control = SimProcessControlPort::new();
            for payload in &payloads {
                control.push_child(SimChildScript::completed(
                    ProcessExit::SUCCESS,
                    payload.as_bytes().to_vec(),
                    Vec::new(),
                ));
            }
            let mut runner = StdProcessRunner::with_clock_and_control(clock, control);
            if let Ok(program) = ProgramName::try_new("codex".to_owned()) {
                let spec = CommandSpec {
                    program,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                for payload in &payloads {
                    prop_assert_eq!(
                        runner.run(&spec),
                        Ok(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            payload.clone(),
                            String::new()
                        )
                        .with_stdin_delivery(StdinDeliveryState::NotProvided))
                    );
                }
                prop_assert_eq!(runner.control().spawn_count(), payloads.len());
                prop_assert_eq!(runner.control().recorded_specs().len(), payloads.len());
            }
        }

        #[test]
        fn setsid_escape_survivors_drop_to_zero_only_under_full_containment(
            full in any::<bool>(),
            escapes in any::<bool>(),
        ) {
            use symbiote_adapter_cli::{
                ConfirmedTermination, ContainmentTier, ProcessSpawner as _,
                SessionEscapeStatus, SpawnedProcess as _,
            };

            let tier = if full {
                ContainmentTier::FullContainment
            } else {
                ContainmentTier::ProcessGroupOnly
            };
            let mut script = SimChildScript::running().with_containment_tier(tier);
            if escapes {
                script = script.with_setsid_escapee();
            }
            let mut control = SimProcessControlPort::new().with_containment_tier(tier);
            control.push_child(script);
            let mut runner =
                StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), control);
            if let Ok(program) = ProgramName::try_new("codex".to_owned()) {
                let spec = CommandSpec {
                    program,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                if let Ok(mut handle) = runner.spawn(&spec) {
                    prop_assert_eq!(handle.kill(), Ok(()));
                    let witness = handle.poll_stop_status().termination();
                    prop_assert_eq!(witness.map(ConfirmedTermination::containment_tier), Some(tier));
                    if full {
                        prop_assert_eq!(runner.control().surviving_escaped_descendants(), 0);
                        prop_assert_eq!(
                            witness.map(ConfirmedTermination::escape_status),
                            Some(SessionEscapeStatus::Contained)
                        );
                    } else {
                        let expected_escape = if escapes {
                            SessionEscapeStatus::EscapeDetected
                        } else {
                            SessionEscapeStatus::UnverifiedProcessGroupOnly
                        };
                        prop_assert_eq!(
                            witness.map(ConfirmedTermination::escape_status),
                            Some(expected_escape)
                        );
                        prop_assert_eq!(
                            runner.control().surviving_escaped_descendants(),
                            usize::from(escapes)
                        );
                    }
                }
            }
        }
    }
}

#[cfg(feature = "adapters")]
mod sim_cgroup_v2_fs {
    use core::num::NonZeroU32;
    use std::path::Path;

    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        CgroupControlFile, CgroupLeafName, CgroupProcsState, CgroupV2Fs as _, CgroupV2Leaf,
        CgroupV2Root,
    };

    use super::super::SimCgroupV2Fs;

    proptest! {
        #[test]
        fn atomic_cgroup_kill_clears_leader_and_all_escaped_descendants(
            leader_raw in 1u32..50_000,
            descendants in prop::collection::vec(1u32..50_000, 1..=5),
        ) {
            let Ok(root) = CgroupV2Root::try_new("/sys/fs/cgroup/symbiote") else {
                return Ok(());
            };
            let Some(leader) = NonZeroU32::new(leader_raw) else {
                return Ok(());
            };
            let name = CgroupLeafName::for_spawn(leader, 0);
            let fs = SimCgroupV2Fs::new();
            prop_assert_eq!(SimCgroupV2Fs::default().leaf_count(), 0);
            if let Ok(mut leaf) = CgroupV2Leaf::prepare(&root, &name, fs.clone()) {
                prop_assert_eq!(leaf.attach_pid(leader), Ok(()));
                for raw in &descendants {
                    if let Some(pid) = NonZeroU32::new(*raw) {
                        prop_assert!(fs.add_descendant_pid(leaf.leaf_dir(), pid));
                    }
                }
                // Duplicate create_leaf_dir and remove_leaf_dir while populated fail closed;
                // missing leaf paths, invalid UTF-8/PID, and reading write-only `Kill` fail closed.
                let missing = Path::new("/sys/fs/cgroup/symbiote/does-not-exist");
                prop_assert!(!fs.add_descendant_pid(missing, leader));
                prop_assert!(fs.create_leaf_dir(leaf.leaf_dir()).is_err());
                prop_assert!(fs.remove_leaf_dir(missing).is_err());
                prop_assert!(fs.remove_leaf_dir(leaf.leaf_dir()).is_err());
                prop_assert!(fs.write_control_file(missing, CgroupControlFile::Procs, b"1").is_err());
                prop_assert!(
                    fs.write_control_file(leaf.leaf_dir(), CgroupControlFile::Procs, &[0xFF]).is_err()
                );
                prop_assert!(
                    fs.write_control_file(leaf.leaf_dir(), CgroupControlFile::Procs, b"0").is_err()
                );
                prop_assert!(fs.read_control_file(missing, CgroupControlFile::Procs).is_err());
                prop_assert!(fs.read_control_file(leaf.leaf_dir(), CgroupControlFile::Kill).is_err());

                prop_assert_eq!(fs.total_live_pids(), 1 + descendants.len());
                prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Populated));
                prop_assert_eq!(leaf.kill_cgroup(), Ok(()));
                prop_assert_eq!(fs.kill_writes(), 1);
                prop_assert_eq!(fs.total_live_pids(), 0);
                prop_assert_eq!(leaf.probe_empty(), Ok(CgroupProcsState::Empty));
                prop_assert_eq!(leaf.cleanup_leaf(), Ok(()));
                prop_assert_eq!(fs.leaf_count(), 0);
            }

            // Host kernel without `cgroup.kill` rejects Kill writes.
            {
                use std::path::Path;
                use symbiote_adapter_cli::{CgroupControlFile, CgroupV2Fs as _};
                let no_kill = SimCgroupV2Fs::without_kill_control();
                let leaf_dir = Path::new("/sys/fs/cgroup/symbiote/no-kill");
                prop_assert!(!no_kill.control_file_exists(leaf_dir, CgroupControlFile::Kill));
                prop_assert!(no_kill.create_leaf_dir(leaf_dir).is_ok());
                prop_assert!(no_kill.write_control_file(leaf_dir, CgroupControlFile::Kill, b"1").is_err());
            }

            // SimProcessControlPort accessors, spawn errors, empty stdin, WriteError, InitError, and FullContainment escapee status.
            {
                use symbiote_adapter_cli::{
                    ChildEnvPolicy, CommandArgs, CommandSpec, CommandStdin, ContainmentTier,
                    ManagedChildPort as _, ProcessControlPort as _, ProgramName,
                    SessionEscapeStatus,
                };
                use super::super::{SimChildScript, SimOutputPlan, SimProcessControlPort, SimStdinPlan};

                let mut ctrl = SimProcessControlPort::new()
                    .with_containment_tier(ContainmentTier::FullContainment);
                prop_assert_eq!(ctrl.containment_tier(), ContainmentTier::FullContainment);
                ctrl.push_spawn_error("boom");
                let mut s1 = SimChildScript::running()
                    .with_containment_tier(ContainmentTier::FullContainment)
                    .with_setsid_escapee();
                s1.stdin_plan = SimStdinPlan::FromSpec;
                s1.stdout_plan = SimOutputPlan::InitError("out-init".to_owned());
                s1.stderr_plan = SimOutputPlan::StreamError("err-stream".to_owned());
                ctrl.push_child(s1);
                let mut s2 = SimChildScript::running();
                s2.stdin_plan = SimStdinPlan::WriteError("werr".to_owned());
                ctrl.push_child(s2);
                let mut s3 = SimChildScript::running();
                s3.stdin_plan = SimStdinPlan::InitError("ierr".to_owned());
                ctrl.push_child(s3);
                let spec = CommandSpec {
                    program: ProgramName::CODEX,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                let env_pol = ChildEnvPolicy::default();
                prop_assert!(ctrl.spawn_child(&spec, &env_pol).is_err());
                if let Ok(mut child) = ctrl.spawn_child(&spec, &env_pol) {
                    prop_assert_eq!(child.session_escape_status(), SessionEscapeStatus::EscapeDetected);
                    prop_assert!(ctrl.start_stdin(&mut child, &CommandStdin::empty()).is_ok_and(|s| s.is_none()));
                    prop_assert!(ctrl.start_stdout(&mut child).is_err());
                    prop_assert!(ctrl.start_stderr(&mut child).is_ok());
                }
                if let Ok(mut c2) = ctrl.spawn_child(&spec, &env_pol) {
                    prop_assert!(ctrl.start_stdin(&mut c2, &CommandStdin::empty()).is_ok());
                }
                if let Ok(mut c3) = ctrl.spawn_child(&spec, &env_pol) {
                    prop_assert!(ctrl.start_stdin(&mut c3, &CommandStdin::empty()).is_err());
                }
                // Exhausted queue fails closed with io::Error::other.
                prop_assert!(ctrl.spawn_child(&spec, &env_pol).is_err());
                prop_assert_eq!(ctrl.recorded_env_policies().len(), 5);
                prop_assert_eq!(ctrl.direct_kill_calls(), 0);
                prop_assert_eq!(ctrl.zombie_probe_calls(), 0);
                prop_assert_eq!(ctrl.group_probe_calls(), 0);
                prop_assert_eq!(ctrl.reaped_absent_probe_calls(), 0);
                prop_assert_eq!(ctrl.finalize_calls(), 0);
                prop_assert_eq!(ctrl.full_containment_kills(), 0);
            }

            // SimSoftLimitObserver accessors and observe_soft_limit.
            {
                use symbiote_runtime::{BoundedResourceKind, SoftLimitObserver as _};
                let mut obs = super::super::SimSoftLimitObserver::new();
                prop_assert!(obs.is_empty());
                prop_assert_eq!(obs.len(), 0);
                let kind = BoundedResourceKind::members()[0];
                prop_assert_eq!(obs.get(kind), None);
                symbiote_runtime::observe_resource_soft_limit(
                    &mut obs,
                    kind,
                    usize::try_from(kind.expected_worst_case()).unwrap_or(0) + 1,
                );
                prop_assert!(!obs.is_empty());
                prop_assert_eq!(obs.len(), 1);
                prop_assert!(obs.get(kind).is_some());
                prop_assert_eq!(obs.crossings().len(), 1);
                // Direct trait call coverage:
                if let Some(c) = obs.get(kind) {
                    obs.observe_soft_limit(c);
                }
            }
        }
    }
}
