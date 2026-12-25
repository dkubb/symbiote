use proptest::prelude::*;
use symbiote_atlas::sequence;
use symbiote_context::ContextId;
use symbiote_event_log::{CausalDepth, EventCapacity, EventId};
use symbiote_kernel::{CapabilityId, Fact, SessionId};
use symbiote_petri::GuardTag;

use super::{AdmitMode, EventLedger, RejectedEntry};
use crate::domain::{StoreCapacityResource, StoreCausalRefusalKind};
use crate::event_store::{StoreCausalViolation, StoreError};

fn start_fact(sid: u64) -> Option<Fact> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    Some(Fact::SessionStarted {
        session: SessionId::try_from_u64(sid)?,
        workflow: wf,
        initial_context_id: ContextId::const_new::<1>(),
        entry_outcome: GuardTag::const_new::<1>(),
        run_salt: None,
        causes: Vec::new(),
    })
}

mod event_ledger {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn admit_and_rejected_entry_enforce_disjointness_depth_and_caps(
            prod in 1u16..=8,
            seq in 1u64..=100,
            reason_text in "[a-z0-9_-]{1,12}",
        ) {
            if let (Ok(e1), Ok(e2), Ok(e3), Some(fact)) = (
                EventId::try_new(prod, seq),
                EventId::try_new(prod, seq + 1),
                EventId::try_new(prod, seq + 2),
                start_fact(1),
            ) {
                let mut ledger = EventLedger::with_limits(EventCapacity::const_new::<1>(), 16);
                prop_assert!(ledger.is_empty());
                prop_assert!(!ledger.contains(e1));
                prop_assert!(ledger.accepted().is_empty());
                prop_assert!(ledger.rejected_reasons().is_empty());

                // Persist error leaves ledger unchanged.
                prop_assert_eq!(
                    ledger.admit(e1, fact.clone(), CausalDepth::ZERO, AdmitMode::Live, &mut || {
                        Err(StoreError::LockHeld)
                    }),
                    Err(StoreError::LockHeld)
                );
                prop_assert!(ledger.is_empty());

                // Depth mismatch in Live and Replay modes leaves ledger unchanged.
                let wrong_depth = CausalDepth::const_new::<9>();
                prop_assert_eq!(
                    ledger.admit(e1, fact.clone(), wrong_depth, AdmitMode::Live, &mut || Ok(())),
                    Err(StoreError::CausalViolation(
                        StoreCausalViolation::CausalDepthMismatch {
                            id: e1,
                            expected: CausalDepth::ZERO,
                            actual: wrong_depth,
                        }
                    ))
                );
                #[cfg(feature = "serde")]
                {
                    let replay_mismatch = ledger.admit(
                        e1,
                        fact.clone(),
                        wrong_depth,
                        AdmitMode::Replay { line: 3 },
                        &mut || Ok(()),
                    );
                    let is_corrupt_depth = matches!(
                        replay_mismatch,
                        Err(StoreError::CorruptLog { line: Some(3), .. })
                    );
                    prop_assert!(is_corrupt_depth);
                }

                // Valid admission succeeds and blocks duplicate/rejected reuse.
                let admitted = ledger.admit(e1, fact.clone(), CausalDepth::ZERO, AdmitMode::Live, &mut || Ok(()));
                prop_assert!(admitted.is_ok());
                prop_assert!(!ledger.is_empty());
                prop_assert!(ledger.contains(e1));
                prop_assert_eq!(ledger.accepted().len(), 1);
                prop_assert_eq!(ledger.snapshot().accepted.len(), 1);

                // Fresh causal refusal (MissingCause) hits the persist-callback refusal arm without mutating ledger.
                if let Ok(unknown) = EventId::try_new(99, 1) {
                    let missing_cause_fact = symbiote_kernel::Fact::JobRunning {
                        job: symbiote_kernel::JobId::const_new::<1>(),
                        causes: vec![unknown],
                    };
                    prop_assert_eq!(
                        ledger.admit(e2, missing_cause_fact, CausalDepth::const_new::<1>(), AdmitMode::Live, &mut || Ok(())),
                        Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                            id: e2,
                            kind: StoreCausalRefusalKind::MissingCause,
                        }))
                    );
                    prop_assert!(!ledger.contains(e2));
                }

                // Duplicate accepted ID fails in both Live and Replay modes.
                let dup_live = ledger.admit(e1, fact.clone(), CausalDepth::ZERO, AdmitMode::Live, &mut || Ok(()));
                prop_assert_eq!(
                    dup_live,
                    Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                        id: e1,
                        kind: StoreCausalRefusalKind::RepeatedAcceptedId,
                    }))
                );
                #[cfg(feature = "serde")]
                {
                    let dup_replay = ledger.admit(
                        e1,
                        fact.clone(),
                        CausalDepth::ZERO,
                        AdmitMode::Replay { line: 4 },
                        &mut || Ok(()),
                    );
                    let is_corrupt_dup = matches!(
                        dup_replay,
                        Err(StoreError::CorruptLog { line: Some(4), .. })
                    );
                    prop_assert!(is_corrupt_dup);
                }

                // rejected_entry classifies AlreadyAccepted, Fresh, AlreadyRejected, and Full.
                let already_acc = ledger.rejected_entry(e1);
                let is_already_acc = matches!(already_acc, Ok(RejectedEntry::AlreadyAccepted));
                prop_assert!(is_already_acc);

                // Reason exceeding byte cap fails without consuming the slot.
                let oversized = "x".repeat(32);
                if let Ok(RejectedEntry::Fresh(fresh)) = ledger.rejected_entry(e2) {
                    prop_assert_eq!(
                        fresh.reserve(oversized).err(),
                        Some(StoreError::CapacityExceeded {
                            resource: StoreCapacityResource::RejectedReasonBytes,
                            limit: 16,
                        })
                    );
                }
                prop_assert!(!ledger.contains(e2));

                // Valid fresh reservation commits into rejected_reasons and snapshot.
                if let Ok(RejectedEntry::Fresh(fresh)) = ledger.rejected_entry(e2)
                    && let Ok(slot) = fresh.reserve(reason_text.clone())
                {
                    slot.commit();
                }
                prop_assert!(ledger.contains(e2));
                prop_assert_eq!(ledger.rejected_reasons(), &[(e2, reason_text)]);
                prop_assert_eq!(ledger.snapshot().rejected, vec![e2]);

                // Re-admitting a rejected ID fails closed.
                prop_assert_eq!(
                    ledger.admit(e2, fact, CausalDepth::ZERO, AdmitMode::Live, &mut || Ok(())),
                    Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                        id: e2,
                        kind: StoreCausalRefusalKind::RepeatedRejectedId,
                    }))
                );

                // AlreadyRejected & RejectedEvents cap exceeded.
                let already_rej = ledger.rejected_entry(e2);
                let is_already_rej = matches!(already_rej, Ok(RejectedEntry::AlreadyRejected));
                prop_assert!(is_already_rej);
                prop_assert_eq!(
                    ledger.rejected_entry(e3).err(),
                    Some(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::RejectedEvents,
                        limit: 1,
                    })
                );

                // Non-empty rejected-only ledger reports !is_empty().
                let mut rej_only = EventLedger::with_limits(EventCapacity::const_new::<2>(), 32);
                if let Ok(RejectedEntry::Fresh(fresh)) = rej_only.rejected_entry(e2)
                    && let Ok(slot) = fresh.reserve("r".to_owned())
                {
                    slot.commit();
                }
                prop_assert!(!rej_only.is_empty());
            }
        }
    }
}
