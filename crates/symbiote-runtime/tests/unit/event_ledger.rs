use symbiote_event_log::{CausalDepth, EventCapacity, EventId};
use symbiote_kernel::{Fact, JobId};

use super::{AdmitMode, EventLedger, RejectedEntry};
use crate::domain::{StoreCapacityResource, StoreCausalRefusalKind};
use crate::event_store::{StoreCausalViolation, StoreError};

fn id(seq: u64) -> Option<EventId> {
    EventId::try_new(9, seq).ok()
}

fn reject(ledger: &mut EventLedger, id: EventId, reason: &str) -> Result<bool, StoreError> {
    match ledger.rejected_entry(id)? {
        RejectedEntry::Fresh(fresh) => {
            fresh.reserve(reason.to_owned())?.commit();
            Ok(true)
        }
        RejectedEntry::AlreadyAccepted | RejectedEntry::AlreadyRejected => Ok(false),
    }
}

/// Every view of the rejected events must describe the same identifiers and bytes.
fn assert_views_agree(ledger: &EventLedger) {
    let listed: Vec<EventId> = ledger.rejected_reasons().iter().map(|(id, _)| *id).collect();
    assert_eq!(ledger.snapshot().rejected, listed);
    assert!(ledger.log.rejected().is_empty());
    assert!(listed.iter().all(|&id| ledger.contains(id)));
}

#[test]
fn dropping_a_reservation_at_either_step_changes_nothing() {
    let checked = id(1).map(|first| {
        let mut ledger = EventLedger::with_limits(EventCapacity::const_new::<2>(), 8);
        let untouched = ledger.clone();
        drop(ledger.rejected_entry(first));
        assert_eq!(ledger, untouched);
        if let Ok(RejectedEntry::Fresh(fresh)) = ledger.rejected_entry(first) {
            drop(fresh.reserve("four".to_owned()));
        }
        assert_eq!(ledger, untouched);
        assert!(ledger.is_empty());
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn both_caps_refuse_without_separating_identifiers_from_reasons() {
    let checked = id(1).zip(id(2)).zip(id(3)).map(|((first, second), third)| {
        let mut ledger = EventLedger::with_limits(EventCapacity::const_new::<2>(), 6);
        assert_eq!(reject(&mut ledger, first, "abcd"), Ok(true));
        assert_eq!(reject(&mut ledger, first, "again"), Ok(false));
        assert_eq!(
            reject(&mut ledger, second, "efg"),
            Err(StoreError::CapacityExceeded {
                resource: StoreCapacityResource::RejectedReasonBytes,
                limit: 6,
            })
        );
        assert_views_agree(&ledger);
        assert!(!ledger.contains(second));
        assert_eq!(reject(&mut ledger, second, "ef"), Ok(true));
        assert_eq!(
            reject(&mut ledger, third, ""),
            Err(StoreError::CapacityExceeded {
                resource: StoreCapacityResource::RejectedEvents,
                limit: 2,
            })
        );
        assert_views_agree(&ledger);
        assert_eq!(ledger.rejected_reasons().len(), 2);
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn a_full_rejected_set_does_not_hide_why_an_event_is_invalid() {
    let checked = (|| {
        let event = |producer, seq| EventId::try_new(producer, seq).ok();
        let (root, child, unknown) = (event(1, 5)?, event(2, 1)?, event(3, 1)?);
        let mut ledger = EventLedger::with_limits(EventCapacity::const_new::<1>(), 8);
        let propose = |ledger: &mut EventLedger, id, depth, causes: &[EventId]| {
            let payload =
                Fact::JobRunning { job: JobId::const_new::<1>(), causes: causes.to_vec() };
            ledger.admit(id, payload, depth, AdmitMode::Live, &mut || Ok(()))
        };
        let (zero, one) = (CausalDepth::const_new::<0>(), CausalDepth::const_new::<1>());
        assert!(propose(&mut ledger, root, zero, &[]).is_ok());
        assert!(propose(&mut ledger, child, one, &[root]).is_ok());
        assert_eq!(reject(&mut ledger, id(1)?, "full"), Ok(true));

        let untouched = ledger.clone();
        let missing = propose(&mut ledger, event(2, 2)?, one, &[unknown]);
        assert_eq!(
            missing,
            Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                id: event(2, 2)?,
                kind: StoreCausalRefusalKind::MissingCause,
            }))
        );
        let disordered = propose(&mut ledger, event(1, 4)?, one, &[child]);
        assert_eq!(
            disordered,
            Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                id: event(1, 4)?,
                kind: StoreCausalRefusalKind::NonMonotonicProducerCause,
            }))
        );
        let rejected = propose(&mut ledger, id(1)?, zero, &[]);
        assert_eq!(
            rejected,
            Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                id: id(1)?,
                kind: StoreCausalRefusalKind::RepeatedRejectedId,
            }))
        );
        assert_eq!(ledger, untouched);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// The log refuses a repeated identifier before it asks for the write.
#[test]
fn an_accepted_identifier_is_refused_again_without_a_write() {
    let checked = (|| {
        let mut ledger = EventLedger::with_limits(EventCapacity::const_new::<2>(), 8);
        let first = id(1)?;
        let payload = || Fact::JobRunning { job: JobId::const_new::<1>(), causes: Vec::new() };
        let zero = CausalDepth::const_new::<0>();
        assert!(ledger.admit(first, payload(), zero, AdmitMode::Live, &mut || Ok(())).is_ok());

        let untouched = ledger.clone();
        let mut writes = 0;
        let repeated = ledger.admit(first, payload(), zero, AdmitMode::Live, &mut || {
            writes += 1;
            Ok(())
        });
        assert_eq!(
            repeated,
            Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                id: first,
                kind: StoreCausalRefusalKind::RepeatedAcceptedId,
            }))
        );
        assert_eq!(writes, 0);
        assert_eq!(ledger, untouched);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
