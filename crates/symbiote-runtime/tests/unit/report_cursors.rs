use std::collections::BTreeMap;

use symbiote_kernel::JobId;

use super::{ReportCursors, may_have_number};
use crate::domain::{JobReportCursor, JobReportSeq};

const JOB: JobId = JobId::const_new::<1>();
const OTHER: JobId = JobId::const_new::<2>();
const C1: JobReportCursor = JobReportCursor::Next(JobReportSeq::INITIAL);
const C2: JobReportCursor = JobReportCursor::Next(JobReportSeq::const_new::<2>());
const C3: JobReportCursor = JobReportCursor::Next(JobReportSeq::const_new::<3>());

/// Add a record for [`C2`] that persists at once, or return the cap.
fn add(cursors: &mut ReportCursors, job: JobId) -> Result<(), usize> {
    cursors.reserve_record(job, C2)?.commit_after(|| Ok(()))
}

#[test]
fn a_cursor_only_moves_forward_and_only_for_its_job() {
    let mut cursors = ReportCursors::with_max_records(0);
    assert!(!cursors.covers(JOB, C2));

    for next in [C2, C3, C2] {
        cursors.advance(JOB, next);
    }
    cursors.advance(OTHER, C2);

    assert_eq!(cursors.to_map(), BTreeMap::from([(JOB, C3), (OTHER, C2)]));
    assert!(cursors.covers(JOB, C3));
    assert!(!cursors.covers(OTHER, C3));
    assert_eq!(cursors.records, 0);
}

#[test]
fn only_a_persisted_record_counts_and_moves_the_cursor() {
    let mut cursors = ReportCursors::with_max_records(1);
    cursors.advance(OTHER, C1);
    let before = cursors.clone();

    let failed = cursors.reserve_record(JOB, C2).map(|slot| slot.commit_after(|| Err("disk")));
    assert_eq!(failed.ok(), Some(Err("disk")));
    assert_eq!(cursors, before);

    assert_eq!(add(&mut cursors, JOB), Ok(()));
    assert_eq!(cursors.to_map(), BTreeMap::from([(JOB, C2), (OTHER, C1)]));
    let full = cursors.clone();
    assert_eq!(add(&mut cursors, OTHER), Err(1));
    assert_eq!(cursors, full);

    let mut wider = cursors.clone().capped_at(2);
    assert_eq!(add(&mut wider, OTHER), Ok(()));
    assert_eq!((cursors.records, wider.records), (1, 2));
    assert_eq!(wider.to_map(), BTreeMap::from([(JOB, C2), (OTHER, C2)]));
}

#[test]
fn may_have_number_excludes_only_digest_without_cursor() {
    assert!(may_have_number(false, false));
    assert!(may_have_number(false, true));
    assert!(!may_have_number(true, false));
    assert!(may_have_number(true, true));
}

#[test]
fn rebuild_uses_count_only_without_stored_cursor_and_saturates_at_max() {
    let mut cursors = ReportCursors::with_max_records(0);
    cursors.advance(JOB, C2);
    cursors.rebuild(JOB, 10);
    cursors.rebuild(OTHER, 0);
    let max_job = JobId::const_new::<3>();
    cursors.rebuild(max_job, JobReportSeq::MAX.as_u64());

    assert_eq!(
        cursors.to_map(),
        BTreeMap::from([(JOB, C2), (OTHER, C1), (max_job, JobReportCursor::Exhausted),])
    );
}
