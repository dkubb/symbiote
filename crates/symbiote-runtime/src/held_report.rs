//! What becomes of a report that a worker still holds, as one proved decision.

use crate::domain::{JobReportCursor, JobReportSeq};

verin::verus! {
    /// What the log tells about the report that used a sequence number first.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum NumberRecord {
        /// It is the same report, so the one in hand is a repeat.
        Same,
        /// It is another report.
        Different,
        /// The log holds no digest for the number: it is unused, or its report was refused,
        /// dropped, skipped, or stored by an older version.
        Unknown,
    }

    /// What the store and queue know about a report that a worker holds.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum HeldReport {
        /// The report has a sequence number. `stored` is the cursor of its `Job`.
        Sequenced {
            /// Sequence number of the report.
            seq: JobReportSeq,
            /// Cursor that the store holds for the `Job`.
            stored: Option<JobReportCursor>,
            /// What the log tells about the report that used the number.
            record: NumberRecord,
        },
        /// The report has no number, and the same evidence or doubt waits in the queue.
        WaitsInQueue,
        /// The report has no number and says that its `Job` is in doubt.
        Doubt {
            /// Whether the last phase change of the `Job` put it in doubt.
            in_doubt: bool,
            /// Whether a worker report caused that change.
            by_worker: bool,
        },
        /// Any other report without a number.
        Unsequenced {
            /// Whether the log holds an event that counts as the result of this report.
            recorded: bool,
        },
    }

    /// What becomes of a report that a worker holds.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum HeldReportFate {
        /// The worker keeps it, because it already waits in the queue to be stored.
        LeaveHeld,
        /// The worker may forget it, because it was processed before.
        ForgetProcessed,
        /// The worker may forget it, because another report used its sequence number.
        ForgetReused(JobReportSeq),
        /// The worker may forget it, because its sequence number is used up and the log cannot
        /// tell whether by the same report.
        ForgetUsed(JobReportSeq),
        /// The worker may forget it, because it may be dropped.
        ForgetCapped,
        /// The worker keeps it, and the queue takes it in.
        Queue,
    }

    impl HeldReport {
        /// Specification test that the report was processed before.
        ///
        /// For a numbered report only its number counts: an equal report with another number
        /// is another report.
        pub(crate) open spec fn spec_processed(self) -> bool {
            match self {
                Self::Sequenced { seq, stored, .. } => stored matches Some(cursor)
                    && cursor.spec_is_consumed(seq),
                Self::WaitsInQueue => false,
                Self::Doubt { in_doubt, by_worker } => in_doubt && by_worker,
                Self::Unsequenced { recorded } => recorded,
            }
        }

        /// Specification test that the log holds `what` about the number of the report.
        pub(crate) open spec fn spec_record_is(self, what: NumberRecord) -> bool {
            self matches Self::Sequenced { record, .. } && record == what
        }

        /// Decide what becomes of the report. Recovery asks this about the report that the worker
        /// holds, and a tick asks this about each report in the queue before settling it.
        ///
        /// A number at or above the cursor was not used yet, so its report is new, even if earlier
        /// numbers were skipped. `capped` tells that it may be dropped: a cap is reached, or it is
        /// evidence for a `Job` whose cancellation was requested.
        pub(crate) const fn fate(self, capped: bool) -> (out: HeldReportFate)
            ensures
                out is LeaveHeld <==> self is WaitsInQueue,
                out is ForgetProcessed <==> self.spec_processed()
                    && !self.spec_record_is(NumberRecord::Different)
                    && !self.spec_record_is(NumberRecord::Unknown),
                out is ForgetReused <==> self.spec_processed()
                    && self.spec_record_is(NumberRecord::Different),
                out is ForgetUsed <==> self.spec_processed()
                    && self.spec_record_is(NumberRecord::Unknown),
                out matches HeldReportFate::ForgetReused(told)
                    ==> (self matches Self::Sequenced { seq, .. } && seq == told),
                out matches HeldReportFate::ForgetUsed(told)
                    ==> (self matches Self::Sequenced { seq, .. } && seq == told),
                out is ForgetCapped <==> capped && !self.spec_processed()
                    && !(self is WaitsInQueue),
                out is Queue <==> !capped && !self.spec_processed()
                    && !(self is WaitsInQueue),
        {
            let processed = match self {
                Self::WaitsInQueue => return HeldReportFate::LeaveHeld,
                Self::Sequenced { seq, stored: Some(cursor), .. } => cursor.is_consumed(seq),
                Self::Sequenced { stored: None, .. } => false,
                Self::Doubt { in_doubt, by_worker } => in_doubt && by_worker,
                Self::Unsequenced { recorded } => recorded,
            };
            if processed {
                match self {
                    Self::Sequenced { seq, record: NumberRecord::Different, .. } => {
                        HeldReportFate::ForgetReused(seq)
                    }
                    Self::Sequenced { seq, record: NumberRecord::Unknown, .. } => {
                        HeldReportFate::ForgetUsed(seq)
                    }
                    _ => HeldReportFate::ForgetProcessed,
                }
            } else if capped {
                HeldReportFate::ForgetCapped
            } else {
                HeldReportFate::Queue
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/held_report.rs"]
mod tests;
