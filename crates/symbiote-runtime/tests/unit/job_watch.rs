use std::collections::BTreeSet;

use symbiote_kernel::{JobId, JobPhase};

use super::{JobWatch, JobWatches, LostJob, ReportOrigin, WorkerSync, if_lost};

#[test]
fn report_origin_and_worker_sync_transitions_match_contract() {
    assert!(!ReportOrigin::Polled.may_be_of_another_worker());
    assert!(!ReportOrigin::Held.may_be_of_another_worker());
    assert!(ReportOrigin::Displaced.may_be_of_another_worker());
    assert_eq!(ReportOrigin::Polled, ReportOrigin::Polled);
    assert_ne!(ReportOrigin::Held, ReportOrigin::Displaced);
    assert_ne!(format!("{:?}", ReportOrigin::Polled), "");

    assert!(!WorkerSync::Done.is_due());
    assert!(WorkerSync::Due.is_due());
    assert!(WorkerSync::DueForNewWorker.is_due());
    assert!(!WorkerSync::Done.is_for_new_worker());
    assert!(!WorkerSync::Due.is_for_new_worker());
    assert!(WorkerSync::DueForNewWorker.is_for_new_worker());

    assert_eq!(WorkerSync::Done.worker_borrowed(), WorkerSync::Due);
    assert_eq!(WorkerSync::Due.worker_borrowed(), WorkerSync::Due);
    assert_eq!(WorkerSync::DueForNewWorker.worker_borrowed(), WorkerSync::DueForNewWorker);

    assert_eq!(WorkerSync::Done.worker_bound(true, true), WorkerSync::Done);
    assert_eq!(WorkerSync::Due.worker_bound(true, true), WorkerSync::DueForNewWorker);
    assert_eq!(WorkerSync::Due.worker_bound(false, true), WorkerSync::Due);
    assert_eq!(WorkerSync::Due.worker_bound(true, false), WorkerSync::Due);
    assert_eq!(WorkerSync::DueForNewWorker.worker_bound(false, false), WorkerSync::DueForNewWorker);
    assert_ne!(format!("{:?}", WorkerSync::Due), "");
}

#[test]
fn if_lost_and_job_watch_rules_cover_all_phases_and_transitions() {
    for (phase, expected) in [
        (JobPhase::Created, None),
        (JobPhase::Submitted, Some(LostJob::Doubt)),
        (JobPhase::Running, Some(LostJob::Doubt)),
        (JobPhase::CancelObserved, Some(LostJob::Cancel)),
        (JobPhase::InDoubt, None),
        (JobPhase::Succeeded, None),
        (JobPhase::Failed, None),
        (JobPhase::Cancelled, None),
        (JobPhase::Retried, None),
    ] {
        assert_eq!(if_lost(phase), expected);
    }
    assert_ne!(format!("{:?}", LostJob::Doubt), "");

    let empty = JobWatch::nothing();
    assert!(empty.is_nothing());
    assert_eq!(empty.lost(JobPhase::Running, false), None);

    // New worker notes both check and claim if owned.
    let watched = empty.after_worker_change(JobPhase::Running, true, true);
    assert!(!watched.is_nothing());
    assert_eq!(watched.lost(JobPhase::Running, true), None);
    assert_eq!(watched.lost(JobPhase::Running, false), Some(LostJob::Doubt));
    assert_eq!(watched.lost(JobPhase::CancelObserved, false), Some(LostJob::Cancel));
    assert_ne!(format!("{watched:?}"), "");

    // After loss recorded, checked clears while claim persists.
    let unchecked = watched.unchecked();
    assert!(!unchecked.is_nothing());
    assert_eq!(unchecked.lost(JobPhase::Running, false), None);

    // Claimed job losing ownership on worker change becomes checked again.
    let lost_claim = unchecked.after_worker_change(JobPhase::Running, false, false);
    assert_eq!(lost_claim.lost(JobPhase::Running, false), Some(LostJob::Doubt));

    // Held/displaced run reports set checked; polled does not.
    let polled_unowned = empty.after_run_report(ReportOrigin::Polled, false);
    assert!(polled_unowned.is_nothing());
    let held_unowned = empty.after_run_report(ReportOrigin::Held, false);
    assert_eq!(held_unowned.lost(JobPhase::Running, false), Some(LostJob::Doubt));
}

#[test]
fn job_watches_tracks_unknown_inactive_and_lost_jobs() {
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let mut watches = JobWatches::new();
    assert_ne!(format!("{watches:?}"), "");

    // Polled dispatch with unowned worker stores nothing.
    watches.dispatched(j1, false);
    assert_eq!(watches.next_lost(&|_| Some(JobPhase::Running), &|_| false), None);

    // Unknown job phase clears existing watch on worker_changed.
    watches.runs(j1, ReportOrigin::Held, false);
    watches.worker_changed(BTreeSet::from([j1, j2]), false, &|_| None, &|_| false);
    assert_eq!(watches.next_lost(&|_| Some(JobPhase::Running), &|_| false), None);

    // Active CancelObserved job reported lost as Cancel, then cleared by loss_recorded / ended.
    watches.worker_changed(
        BTreeSet::from([j1]),
        true,
        &|j| (j == j1).then_some(JobPhase::CancelObserved),
        &|_| false,
    );
    assert_eq!(
        watches.next_lost(&|j| (j == j1).then_some(JobPhase::CancelObserved), &|_| false),
        Some((j1, LostJob::Cancel))
    );
    watches.loss_recorded(j1);
    assert_eq!(watches.next_lost(&|_| Some(JobPhase::CancelObserved), &|_| false), None);

    // Checked job whose phase no longer needs a worker is pruned by next_lost.
    watches.runs(j2, ReportOrigin::Displaced, false);
    assert_eq!(watches.next_lost(&|_| Some(JobPhase::Succeeded), &|_| false), None);
    watches.runs(j2, ReportOrigin::Displaced, true);
    watches.ended(j2);
    assert_eq!(watches.next_lost(&|_| Some(JobPhase::Running), &|_| false), None);
}
