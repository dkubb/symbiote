//! Per-job and per-log refusal storage bounds with a Verus-verified room decision.

/// Maximum refused worker reports that one [`crate::Coordinator`] stores for one `Job`.
///
/// A protocol-compliant worker emits at most eight report kinds per `Job`: started,
/// in doubt, reconciled, retry evidence, cancel acknowledgement (with or without
/// token), late notification, and a terminal success or failure. If each is refused
/// once and retried, that produces `16` refusals (`1x` soft limit); this constant is
/// the `2x` hard bound (`32`).
pub const MAX_STORED_REFUSALS_PER_JOB: u32 = 32;

/// Closed classification of which limit prevented a refusal from being stored.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RefusalLimit {
    /// The `Job` already has [`MAX_STORED_REFUSALS_PER_JOB`] stored refusals in this coordinator.
    #[verin(wire = "job")]
    Job,
    /// The `EventLog` or its durable store has no remaining room for refusals.
    #[verin(wire = "log")]
    Log,
}

verin::verus! {
    /// Decision returned by [`refusal_room`] describing whether the next refusal
    /// can be persisted, takes the final available slot, or must be dropped.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum RefusalRoom {
        /// Refusal can be stored with at least one more slot remaining afterward.
        Free,
        /// Refusal can be stored, taking the final slot under the named limit.
        Last(RefusalLimit),
        /// Refusal cannot be stored because the named limit is already reached.
        Full(RefusalLimit),
    }

    /// Decide whether the next refusal can be stored when the `Job` currently has
    /// `of_job` stored refusals and the log holds `in_log` of at most `max_in_log`.
    pub(crate) const fn refusal_room(
        of_job: u32,
        in_log: usize,
        max_in_log: usize,
    ) -> (out: RefusalRoom)
        ensures
            out is Full <==> of_job >= 32 || in_log >= max_in_log,
            out == RefusalRoom::Full(RefusalLimit::Job) <==> of_job >= 32,
            out is Last <==> !(out is Full) && (of_job == 31 || in_log + 1 == max_in_log),
            out == RefusalRoom::Last(RefusalLimit::Job) <==> of_job == 31 && in_log < max_in_log,
    {
        if of_job >= 32 {
            RefusalRoom::Full(RefusalLimit::Job)
        } else if in_log >= max_in_log {
            RefusalRoom::Full(RefusalLimit::Log)
        } else if of_job == 31 {
            RefusalRoom::Last(RefusalLimit::Job)
        } else if max_in_log - in_log == 1 {
            RefusalRoom::Last(RefusalLimit::Log)
        } else {
            RefusalRoom::Free
        }
    }
}

const _: () = assert!(MAX_STORED_REFUSALS_PER_JOB == 32);

impl RefusalRoom {
    /// Format refusal reason text for the store, noting when this refusal takes the
    /// final stored slot under a limit.
    pub(crate) fn describe(self, refusal: &dyn core::fmt::Display) -> String {
        match self {
            Self::Last(RefusalLimit::Job) => format!(
                "refusal {MAX_STORED_REFUSALS_PER_JOB} of this job, later ones are not stored \
                 until the session is opened again: {refusal}"
            ),
            Self::Last(RefusalLimit::Log) => format!(
                "last refusal that this log has room for, later ones are not stored: {refusal}"
            ),
            Self::Free | Self::Full(_) => refusal.to_string(),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/refusal_limit.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/refusal_limit.rs"]
mod proptests;
