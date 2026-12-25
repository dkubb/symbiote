use proptest::prelude::*;
use symbiote_event_log::EventId;
use symbiote_runtime::EventLogStore;

use super::FaultyEventLogStore;
use crate::fault::Percent;
use crate::rng::SimSeed;

mod faulty_event_log_store {
    use super::*;

    fn sample_worker_succeeded(
        seq: u64,
        job: symbiote_kernel::JobId,
        outcome: symbiote_petri::GuardTag,
        with_expansion: bool,
    ) -> Option<symbiote_event_log::Accepted<symbiote_kernel::Fact>> {
        let wf =
            symbiote_atlas::sequence(vec![symbiote_kernel::CapabilityId::const_new::<1>()]).ok()?;
        let id = EventId::try_new(2, seq).ok()?;
        let mut log = symbiote_event_log::EventLog::<symbiote_kernel::Fact>::new();
        let fact = symbiote_kernel::Fact::JobSucceeded {
            job,
            outcome,
            output_context_id: symbiote_context::ContextId::const_new::<2>(),
            proposed_expansion: with_expansion.then_some(wf),
            causes: Vec::new(),
        };
        log.admit(
            symbiote_event_log::Proposal::<symbiote_kernel::Fact, ()>::new(id, fact),
            |_, _| Ok::<(), ()>(()),
        )
        .ok()
    }

    mod injected_cursor_faults {
        use super::*;

        proptest! {
            #[test]
            fn counts_standalone_cursor_faults_independently_of_rejected_faults(
                seed in any::<u64>(),
                raw_pct in 0u8..=100,
                cap in 0usize..=4,
            ) {
                if let Ok(pct) = Percent::try_new(raw_pct) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    let c2 = symbiote_runtime::JobReportCursor::Next(
                        symbiote_runtime::JobReportSeq::const_new::<2>(),
                    );
                    let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                        .with_max_consecutive_faults(cap);
                    let mut faults = 0usize;
                    while store.persist_job_report_cursor(j1, c2).is_err() {
                        faults += 1;
                        prop_assert!(faults <= cap);
                    }
                    prop_assert_eq!(store.injected_cursor_faults(), faults);
                    prop_assert_eq!(store.injected_rejected_faults(), 0);
                    prop_assert_eq!(store.injected_accepted_faults(), 0);
                    prop_assert!(store.inner().load_snapshot().is_ok());
                }
            }
        }
    }

    mod sim_tick_helpers {
        use symbiote_kernel::{JobId, KernelError};
        use symbiote_runtime::{RuntimeError, StoreError, StoreKind, TickKind, TickOutcome};
        use symbiote_scheduler::Capacity;

        use super::super::super::{
            SimTickCoordOps, SimTickStep, classify_sim_tick_outcome, drain_while_some_dyn,
            drive_ticks_until_done_dyn, ensure_completed, ensure_oracle, ensure_snapshot_parity,
            finish_oracle, record_check, retry_store_write_dyn, step_sim_worker_or_halt,
            step_tick_with_store_parity_dyn, store_err_to_sim,
        };
        use super::*;
        use crate::SimError;
        use crate::fault::FaultProfile;
        use crate::oracle::OracleError;
        use crate::worker::SimWorker;

        struct StubCoord {
            tick_res: Option<Result<TickOutcome, RuntimeError>>,
            verify_err: bool,
            rank_err: bool,
        }

        impl SimTickCoordOps for StubCoord {
            fn tick(&mut self) -> Result<TickOutcome, RuntimeError> {
                self.tick_res.take().unwrap_or(Ok(TickOutcome::Idle))
            }
            fn verify_step_and_store(&self, _cap: Capacity) -> Result<(), OracleError> {
                if self.verify_err {
                    Err(OracleError::StateMismatch { field: "step" })
                } else {
                    Ok(())
                }
            }
            fn verify_ranked_prefix(&self) -> Result<(), OracleError> {
                if self.rank_err {
                    Err(OracleError::StateMismatch { field: "rank" })
                } else {
                    Ok(())
                }
            }
        }

        proptest! {
            #[test]
            fn helper_predicates_retry_loops_and_tick_classifiers_fail_closed(seed in any::<u64>()) {
                let perm_store = StoreError::Poisoned(StoreKind::EventLog);
                prop_assert_eq!(
                    store_err_to_sim(perm_store),
                    SimError::Runtime(RuntimeError::Store(perm_store)),
                );
                prop_assert_eq!(
                    ensure_oracle(false, "o"),
                    Err(SimError::Oracle(OracleError::StateMismatch { field: "o" })),
                );
                prop_assert_eq!(
                    ensure_snapshot_parity(false, "s"),
                    Err(SimError::Oracle(OracleError::StoreSnapshotMismatch { detail: "s" })),
                );
                prop_assert_eq!(
                    ensure_completed(false),
                    Err(SimError::SessionDidNotComplete(TickKind::Idle)),
                );
                let mut latched = None;
                record_check(&mut latched, false, "first");
                record_check(&mut latched, false, "second");
                prop_assert_eq!(
                    finish_oracle(latched),
                    Err(SimError::Oracle(OracleError::StateMismatch { field: "first" })),
                );

                // drive_ticks_until_done_dyn propagates step error and budget exhaustion.
                let mut ticks = 0usize;
                prop_assert_eq!(
                    drive_ticks_until_done_dyn(&mut ticks, 2, &mut |_| {
                        Err(SimError::TickBudgetExceeded { limit: 9 })
                    }),
                    Err(SimError::TickBudgetExceeded { limit: 9 }),
                );
                prop_assert_eq!(
                    drive_ticks_until_done_dyn(&mut ticks, 0, &mut |_| Ok(false)),
                    Err(SimError::TickBudgetExceeded { limit: 0 }),
                );

                // drain_while_some_dyn propagates inner Err.
                prop_assert_eq!(
                    drain_while_some_dyn(&mut || Some(Err(SimError::SessionDidNotComplete(
                        TickKind::Stuck,
                    )))),
                    Err(SimError::SessionDidNotComplete(TickKind::Stuck)),
                );

                // step_sim_worker_or_halt fails closed when worker has no pending work.
                let mut empty_worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
                prop_assert_eq!(
                    step_sim_worker_or_halt(&mut empty_worker, TickKind::Blocked),
                    Err(SimError::SessionDidNotComplete(TickKind::Blocked)),
                );

                // retry_store_write_dyn propagates oracle error on transient fault, permanent store error, and non-store error.
                let mut recovered = 0usize;
                prop_assert_eq!(
                    retry_store_write_dyn(
                        &mut || Err(RuntimeError::Store(StoreError::LockHeld)),
                        &mut || Err(OracleError::StateMismatch { field: "v" }),
                        &mut recovered,
                    ),
                    Err(SimError::Oracle(OracleError::StateMismatch { field: "v" })),
                );
                prop_assert_eq!(
                    retry_store_write_dyn(
                        &mut || Err(RuntimeError::Store(perm_store)),
                        &mut || Ok(()),
                        &mut recovered,
                    ),
                    Err(SimError::Runtime(RuntimeError::Store(perm_store))),
                );
                prop_assert_eq!(
                    retry_store_write_dyn(
                        &mut || Err(RuntimeError::Kernel(KernelError::SessionAlreadyStarted)),
                        &mut || Ok(()),
                        &mut recovered,
                    ),
                    Err(SimError::Runtime(RuntimeError::Kernel(
                        KernelError::SessionAlreadyStarted,
                    ))),
                );

                // step_tick_with_store_parity_dyn covers verify error, ranked-prefix error, transient verify error,
                // permanent store error, and non-store runtime error.
                let cap = Capacity::const_new::<1>();
                let mut t = 0usize;
                let mut sf = 0usize;
                let mut c1 = StubCoord { tick_res: Some(Ok(TickOutcome::Idle)), verify_err: true, rank_err: false };
                prop_assert!(step_tick_with_store_parity_dyn(&mut c1, cap, &mut t, &mut sf).is_err());

                if let Some(ev) = sample_worker_succeeded(
                    1,
                    JobId::const_new::<1>(),
                    symbiote_petri::GuardTag::const_new::<1>(),
                    false,
                ) {
                    // Build a JobSubmitted Accepted fact to exercise ranked-prefix check failure.
                    let mut log = symbiote_event_log::EventLog::<symbiote_kernel::Fact>::new();
                    if let Ok(id) = EventId::try_new(1, 1)
                        && let Ok(sub_ev) = log.admit(
                            symbiote_event_log::Proposal::<symbiote_kernel::Fact, ()>::new(
                                id,
                                symbiote_kernel::Fact::JobSubmitted {
                                    job: JobId::const_new::<1>(),
                                    producer_descriptor_id: None,
                                    deadline_epoch_ms: None,
                                    consumed_guidance_count: None,
                                    causes: Vec::new(),
                                },
                            ),
                            |_, _| Ok::<(), ()>(()),
                        )
                    {
                        let mut c_rank = StubCoord {
                            tick_res: Some(Ok(TickOutcome::Progressed(sub_ev))),
                            verify_err: false,
                            rank_err: true,
                        };
                        prop_assert!(
                            step_tick_with_store_parity_dyn(&mut c_rank, cap, &mut t, &mut sf)
                                .is_err()
                        );
                    }
                    drop(ev);
                }
                let mut c2 = StubCoord {
                    tick_res: Some(Err(RuntimeError::Store(StoreError::LockHeld))),
                    verify_err: true,
                    rank_err: false,
                };
                prop_assert!(step_tick_with_store_parity_dyn(&mut c2, cap, &mut t, &mut sf).is_err());
                let mut c3 = StubCoord {
                    tick_res: Some(Err(RuntimeError::Store(perm_store))),
                    verify_err: false,
                    rank_err: false,
                };
                prop_assert!(step_tick_with_store_parity_dyn(&mut c3, cap, &mut t, &mut sf).is_err());
                let mut c4 = StubCoord {
                    tick_res: Some(Err(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))),
                    verify_err: false,
                    rank_err: false,
                };
                prop_assert!(step_tick_with_store_parity_dyn(&mut c4, cap, &mut t, &mut sf).is_err());

                // classify_sim_tick_outcome Idle (allowed vs disallowed) and Stuck.
                let allowed_idle = classify_sim_tick_outcome(TickOutcome::Idle, true, None);
                let is_idle_blocked = matches!(allowed_idle, Ok(SimTickStep::Blocked(TickKind::Idle, None)));
                prop_assert!(is_idle_blocked);
                let disallowed_idle = classify_sim_tick_outcome(TickOutcome::Idle, false, None);
                prop_assert_eq!(disallowed_idle.err(), Some(SimError::SessionDidNotComplete(TickKind::Idle)));
                let stuck = classify_sim_tick_outcome(TickOutcome::Stuck(Vec::new()), true, None);
                prop_assert_eq!(stuck.err(), Some(SimError::SessionDidNotComplete(TickKind::Stuck)));
            }
        }
    }

    mod total_injected_faults {
        use super::*;

        proptest! {
            #[test]
            fn equals_sum_of_accepted_rejected_and_cursor_faults(
                seed in any::<u64>(),
                raw_pct in 0u8..=100,
                cap in 0usize..=3,
            ) {
                if let (Ok(pct), Ok(rej_id), Some(ev)) = (
                    Percent::try_new(raw_pct),
                    EventId::try_new(2, 2),
                    sample_worker_succeeded(
                        1,
                        symbiote_kernel::JobId::const_new::<1>(),
                        symbiote_petri::GuardTag::const_new::<1>(),
                        false,
                    ),
                ) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    let c2 = symbiote_runtime::JobReportCursor::Next(
                        symbiote_runtime::JobReportSeq::const_new::<2>(),
                    );
                    let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                        .with_max_consecutive_faults(cap);
                    while store.persist_accepted(&ev).is_err() {}
                    while store.persist_rejected(rej_id, "refused").is_err() {}
                    while store.persist_job_report_cursor(j1, c2).is_err() {}
                    prop_assert_eq!(
                        store.total_injected_faults(),
                        store.injected_accepted_faults()
                            + store.injected_rejected_faults()
                            + store.injected_cursor_faults()
                    );
                }
            }
        }
    }

    proptest! {
        #[test]
        fn retries_always_converge_within_consecutive_cap_and_are_deterministic(
            seed in any::<u64>(),
            raw_pct in 0u8..=100,
            cap in 0usize..=4,
        ) {
            if let Ok(pct) = Percent::try_new(raw_pct) {
                let mut a = FaultyEventLogStore::new(SimSeed(seed), pct)
                    .with_max_consecutive_faults(cap);
                let mut b = FaultyEventLogStore::new(SimSeed(seed), pct)
                    .with_max_consecutive_faults(cap);
                for seq in 1u64..=8 {
                    if let Ok(id) = EventId::try_new(2, seq) {
                        let mut attempts_a = 0usize;
                        while a.persist_rejected(id, "refused").is_err() {
                            attempts_a += 1;
                            prop_assert!(attempts_a <= cap);
                        }
                        let mut attempts_b = 0usize;
                        while b.persist_rejected(id, "refused").is_err() {
                            attempts_b += 1;
                            prop_assert!(attempts_b <= cap);
                        }
                        prop_assert_eq!(attempts_a, attempts_b);
                    }
                }
                prop_assert_eq!(a, b);
            }
        }
    }

    mod event_log_store {
        use super::*;

        mod persist_accepted_with_metadata {
            use super::*;

            proptest! {
                #[test]
                fn converges_and_preserves_metadata(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=4,
                    raw_digest in any::<u128>(),
                ) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    if let (Ok(pct), Some(ev)) = (
                        Percent::try_new(raw_pct),
                        sample_worker_succeeded(
                            1,
                            j1,
                            symbiote_petri::GuardTag::const_new::<1>(),
                            true,
                        ),
                    ) {
                        let c2 = symbiote_runtime::JobReportCursor::Next(
                            symbiote_runtime::JobReportSeq::const_new::<2>(),
                        );
                        let meta = symbiote_runtime::AcceptedReportMetadata {
                            report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(
                                raw_digest,
                            )),
                            expansion_identity: Some(
                                symbiote_runtime::ExpansionProposalIdentity::Inline,
                            ),
                            resolved_pattern: None,
                            succeeded_outcome: Some(symbiote_petri::GuardTag::const_new::<1>()),
                            job_report_cursor: Some((j1, c2)),
                        };
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store.persist_accepted_with_metadata(&ev, &meta).is_err() {
                            prop_assert_eq!(store.accepted_report_metadata(ev.id()), None);
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta));
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(c2));
                    }
                }
            }
        }

        mod accepted_report_metadata {
            use super::*;

            proptest! {
                #[test]
                fn returns_none_before_persist_and_exact_metadata_after(
                    raw_digest in any::<u128>(),
                ) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    if let Some(ev) = sample_worker_succeeded(
                        1,
                        j1,
                        symbiote_petri::GuardTag::const_new::<1>(),
                        false,
                    ) {
                        let meta = symbiote_runtime::AcceptedReportMetadata {
                            report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(
                                raw_digest,
                            )),
                            expansion_identity: Some(
                                symbiote_runtime::ExpansionProposalIdentity::None,
                            ),
                            resolved_pattern: None,
                            succeeded_outcome: Some(symbiote_petri::GuardTag::const_new::<1>()),
                            job_report_cursor: None,
                        };
                        let mut store = FaultyEventLogStore::new(SimSeed(1), Percent::ZERO);
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), None);
                        prop_assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta));
                    }
                }
            }
        }

        mod persist_rejected_with_cursor {
            use super::*;

            proptest! {
                #[test]
                fn converges_and_advances_cursor_after_faults_clear(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=4,
                    seq_raw in prop::option::of(1u64..=32),
                ) {
                    let cursor = match seq_raw {
                        Some(raw) => symbiote_runtime::JobReportSeq::try_from_u64(raw)
                            .map(symbiote_runtime::JobReportCursor::Next),
                        None => Some(symbiote_runtime::JobReportCursor::Exhausted),
                    };
                    if let (Ok(pct), Ok(id), Some(cursor)) =
                        (Percent::try_new(raw_pct), EventId::try_new(2, 1), cursor)
                    {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store
                            .persist_rejected_with_cursor(id, "refused", Some((j1, cursor)))
                            .is_err()
                        {
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(cursor));
                    }
                }
            }
        }

        mod persist_job_report_cursor {
            use super::*;

            proptest! {
                #[test]
                fn converges_and_persists_cursor_after_faults_clear(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=4,
                    seq_raw in prop::option::of(1u64..=32),
                ) {
                    let cursor = match seq_raw {
                        Some(raw) => symbiote_runtime::JobReportSeq::try_from_u64(raw)
                            .map(symbiote_runtime::JobReportCursor::Next),
                        None => Some(symbiote_runtime::JobReportCursor::Exhausted),
                    };
                    if let (Ok(pct), Some(cursor)) = (Percent::try_new(raw_pct), cursor) {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store.persist_job_report_cursor(j1, cursor).is_err() {
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(cursor));
                    }
                }
            }
        }

        mod job_report_cursors {
            use super::*;

            proptest! {
                #[test]
                fn returns_maximum_cursor_persisted_across_faulty_retries(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=3,
                    seqs in prop::collection::vec(prop::option::of(1u64..=32), 1..=6),
                ) {
                    if let Ok(pct) = Percent::try_new(raw_pct) {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut max_cursor = None::<symbiote_runtime::JobReportCursor>;
                        for seq_raw in seqs {
                            let cursor = match seq_raw {
                                Some(raw) => symbiote_runtime::JobReportSeq::try_from_u64(raw)
                                    .map(symbiote_runtime::JobReportCursor::Next),
                                None => Some(symbiote_runtime::JobReportCursor::Exhausted),
                            };
                            if let Some(cursor) = cursor {
                                while store.persist_job_report_cursor(j1, cursor).is_err() {}
                                max_cursor = Some(match max_cursor {
                                    Some(prev) => prev.max_cursor(cursor),
                                    None => cursor,
                                });
                            }
                        }
                        if let Some(expected) = max_cursor {
                            prop_assert_eq!(
                                store.job_report_cursors().get(&j1).copied(),
                                Some(expected)
                            );
                        }
                    }
                }
            }
        }
    }
}
