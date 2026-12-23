use super::{HeldReport, HeldReportFate};
use crate::domain::{JobReportCursor, JobReportSeq};

#[test]
fn processed_dominates_capped_across_sequenced_and_unsequenced_reports() {
    let s1 = JobReportSeq::INITIAL;
    let s2 = JobReportSeq::const_new::<2>();
    let c2 = JobReportCursor::Next(s2);

    let cases = [
        (
            HeldReport::Sequenced { seq: s1, stored: Some(c2) },
            false,
            HeldReportFate::ForgetProcessed,
        ),
        (
            HeldReport::Sequenced { seq: s1, stored: Some(c2) },
            true,
            HeldReportFate::ForgetProcessed,
        ),
        (HeldReport::Sequenced { seq: s2, stored: Some(c2) }, false, HeldReportFate::Queue),
        (HeldReport::Sequenced { seq: s2, stored: Some(c2) }, true, HeldReportFate::ForgetCapped),
        (HeldReport::Sequenced { seq: s1, stored: None }, false, HeldReportFate::Queue),
        (HeldReport::Sequenced { seq: s1, stored: None }, true, HeldReportFate::ForgetCapped),
        (HeldReport::WaitsInQueue, false, HeldReportFate::LeaveHeld),
        (HeldReport::WaitsInQueue, true, HeldReportFate::LeaveHeld),
        (
            HeldReport::Doubt { in_doubt: true, by_worker: true },
            false,
            HeldReportFate::ForgetProcessed,
        ),
        (
            HeldReport::Doubt { in_doubt: true, by_worker: true },
            true,
            HeldReportFate::ForgetProcessed,
        ),
        (HeldReport::Doubt { in_doubt: true, by_worker: false }, false, HeldReportFate::Queue),
        (
            HeldReport::Doubt { in_doubt: true, by_worker: false },
            true,
            HeldReportFate::ForgetCapped,
        ),
        (HeldReport::Doubt { in_doubt: false, by_worker: true }, false, HeldReportFate::Queue),
        (
            HeldReport::Doubt { in_doubt: false, by_worker: true },
            true,
            HeldReportFate::ForgetCapped,
        ),
        (HeldReport::Doubt { in_doubt: false, by_worker: false }, false, HeldReportFate::Queue),
        (
            HeldReport::Doubt { in_doubt: false, by_worker: false },
            true,
            HeldReportFate::ForgetCapped,
        ),
        (HeldReport::Unsequenced { recorded: true }, false, HeldReportFate::ForgetProcessed),
        (HeldReport::Unsequenced { recorded: true }, true, HeldReportFate::ForgetProcessed),
        (HeldReport::Unsequenced { recorded: false }, false, HeldReportFate::Queue),
        (HeldReport::Unsequenced { recorded: false }, true, HeldReportFate::ForgetCapped),
    ];

    for (held, capped, expected) in cases {
        assert_eq!(held.fate(capped), expected);
    }
}
