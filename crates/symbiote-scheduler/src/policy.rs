//! Pure unlogged `Ranker` traits and `SchedulerPolicy` admission parameters.

use symbiote_kernel::{CapabilityId, CreatedJobSummary};

use crate::domain::Capacity;

/// Pure deterministic priority key extractor for `Created` `Job` summaries.
///
/// Smaller keys rank ahead of larger keys. Ties break strictly by ascending
/// `(causal_depth, job_id)`.
pub trait Ranker {
    /// Total-ordered priority key produced for each `Created` `Job`.
    type Key: Ord;

    /// Compute the deterministic priority key for `job`.
    fn rank(&self, job: &CreatedJobSummary) -> Self::Key;
}

/// Default [`Ranker`] that assigns a uniform key so `(causal_depth, job_id)`
/// determines the complete submission order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CausalFifoRanker;

impl Ranker for CausalFifoRanker {
    type Key = ();

    #[inline]
    fn rank(&self, _job: &CreatedJobSummary) -> Self::Key {}
}

/// Built-in [`Ranker`] that orders `Created` `Job`s by ascending `CapabilityId`.
///
/// Equal `CapabilityId` values break ties by `(causal_depth, job_id)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CapabilityPriorityRanker;

impl Ranker for CapabilityPriorityRanker {
    type Key = CapabilityId;

    #[inline]
    fn rank(&self, job: &CreatedJobSummary) -> Self::Key {
        job.capability
    }
}

/// Pure unlogged admission parameter pairing a [`Capacity`] bound with a [`Ranker`].
///
/// `SchedulerPolicy` never enters the `EventLog` and may vary across replays
/// without mutating causal history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SchedulerPolicy<R = CausalFifoRanker> {
    capacity: Capacity,
    ranker: R,
}

impl<R> SchedulerPolicy<R> {
    /// Construct a `SchedulerPolicy` with the given [`Capacity`] and [`Ranker`].
    #[inline]
    #[must_use]
    pub const fn new(capacity: Capacity, ranker: R) -> Self {
        Self { capacity, ranker }
    }

    /// Return the configured maximum admitted `Job` [`Capacity`].
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> Capacity {
        self.capacity
    }

    /// Borrow the configured [`Ranker`].
    #[inline]
    #[must_use]
    pub const fn ranker(&self) -> &R {
        &self.ranker
    }
}

#[cfg(test)]
mod tests {
    use symbiote_event_log::CausalDepth;
    use symbiote_kernel::{
        CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID,
    };
    use symbiote_petri::TransitionId;

    use super::{CapabilityPriorityRanker, CausalFifoRanker, Ranker, SchedulerPolicy};
    use crate::domain::Capacity;

    fn sample_summary(
        job_id: JobId,
        capability: CapabilityId,
        depth: CausalDepth,
    ) -> CreatedJobSummary {
        CreatedJobSummary {
            job_id,
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<1>(),
            capability,
            causal_depth: depth,
        }
    }

    fn compare_ranks<R: Ranker>(
        ranker: &R,
        lhs: &CreatedJobSummary,
        rhs: &CreatedJobSummary,
    ) -> core::cmp::Ordering {
        ranker.rank(lhs).cmp(&ranker.rank(rhs))
    }

    mod causal_fifo_ranker {
        use super::*;

        mod ranker {
            use super::*;

            mod rank {
                use super::*;

                #[test]
                fn returns_uniform_unit_key_for_any_summary() {
                    let ranker = CausalFifoRanker;
                    let first = sample_summary(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<10>(),
                        CausalDepth::ZERO,
                    );
                    let second = sample_summary(
                        JobId::const_new::<2>(),
                        CapabilityId::const_new::<2>(),
                        CausalDepth::const_new::<5>(),
                    );
                    assert_eq!(compare_ranks(&ranker, &first, &second), core::cmp::Ordering::Equal);
                }
            }
        }
    }

    mod capability_priority_ranker {
        use super::*;

        mod ranker {
            use super::*;

            mod rank {
                use super::*;

                #[test]
                fn returns_job_capability_identifier_in_ascending_order() {
                    let ranker = CapabilityPriorityRanker;
                    let low = sample_summary(
                        JobId::const_new::<2>(),
                        CapabilityId::const_new::<3>(),
                        CausalDepth::const_new::<4>(),
                    );
                    let high = sample_summary(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<9>(),
                        CausalDepth::ZERO,
                    );
                    assert_eq!(ranker.rank(&low), CapabilityId::const_new::<3>());
                    assert_eq!(ranker.rank(&high), CapabilityId::const_new::<9>());
                    assert_eq!(compare_ranks(&ranker, &low, &high), core::cmp::Ordering::Less);
                }
            }
        }
    }

    mod scheduler_policy {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn constructs_policy_with_capacity_and_ranker() {
                let policy = SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker);
                assert_eq!(policy.capacity(), Capacity::const_new::<4>());
                assert_eq!(policy.ranker(), &CausalFifoRanker);
            }
        }

        mod capacity {
            use super::*;

            #[test]
            fn returns_configured_capacity_bound() {
                let policy =
                    SchedulerPolicy::new(Capacity::const_new::<16>(), CapabilityPriorityRanker);
                assert_eq!(policy.capacity().as_usize(), 16);
            }
        }

        mod ranker {
            use super::*;

            #[test]
            fn borrows_configured_ranker() {
                let policy =
                    SchedulerPolicy::new(Capacity::const_new::<8>(), CapabilityPriorityRanker);
                assert_eq!(policy.ranker(), &CapabilityPriorityRanker);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_event_log::CausalDepth;
    use symbiote_kernel::{
        CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID,
    };
    use symbiote_petri::TransitionId;

    use super::{CapabilityPriorityRanker, CausalFifoRanker, Ranker, SchedulerPolicy};
    use crate::domain::Capacity;

    fn compare_ranks<R: Ranker>(
        ranker: &R,
        lhs: &CreatedJobSummary,
        rhs: &CreatedJobSummary,
    ) -> core::cmp::Ordering {
        ranker.rank(lhs).cmp(&ranker.rank(rhs))
    }

    mod causal_fifo_ranker {
        use super::*;

        mod ranker {
            use super::*;

            mod rank {
                use super::*;

                proptest! {
                    #[test]
                    fn always_yields_equal_unit_key(
                        job_raw_a in 1u64..=10_000,
                        job_raw_b in 1u64..=10_000,
                        cap_raw_a in 1u16..=10_000,
                        cap_raw_b in 1u16..=10_000,
                        depth_raw_a in 0u32..=10_000,
                        depth_raw_b in 0u32..=10_000,
                    ) {
                        if let (
                            Ok(job_a),
                            Ok(job_b),
                            Ok(cap_a),
                            Ok(cap_b),
                            Ok(depth_a),
                            Ok(depth_b),
                        ) = (
                            JobId::try_new(job_raw_a),
                            JobId::try_new(job_raw_b),
                            CapabilityId::try_new(cap_raw_a),
                            CapabilityId::try_new(cap_raw_b),
                            CausalDepth::try_new(depth_raw_a),
                            CausalDepth::try_new(depth_raw_b),
                        ) {
                            let first = CreatedJobSummary {
                                job_id: job_a,
                                scope: ROOT_SCOPE_ID,
                                revision: INITIAL_REVISION_ID,
                                transition: TransitionId::const_new::<1>(),
                                capability: cap_a,
                                causal_depth: depth_a,
                            };
                            let second = CreatedJobSummary {
                                job_id: job_b,
                                scope: ROOT_SCOPE_ID,
                                revision: INITIAL_REVISION_ID,
                                transition: TransitionId::const_new::<1>(),
                                capability: cap_b,
                                causal_depth: depth_b,
                            };
                            prop_assert_eq!(
                                compare_ranks(&CausalFifoRanker, &first, &second),
                                core::cmp::Ordering::Equal
                            );
                        }
                    }
                }
            }
        }
    }

    mod capability_priority_ranker {
        use super::*;

        mod ranker {
            use super::*;

            mod rank {
                use super::*;

                proptest! {
                    #[test]
                    fn returns_exact_summary_capability_id(
                        job_raw in 1u64..=10_000,
                        cap_raw in 1u16..=65_535,
                        depth_raw in 0u32..=10_000,
                    ) {
                        if let (Ok(job_id), Ok(capability), Ok(causal_depth)) = (
                            JobId::try_new(job_raw),
                            CapabilityId::try_new(cap_raw),
                            CausalDepth::try_new(depth_raw),
                        ) {
                            let summary = CreatedJobSummary {
                                job_id,
                                scope: ROOT_SCOPE_ID,
                                revision: INITIAL_REVISION_ID,
                                transition: TransitionId::const_new::<1>(),
                                capability,
                                causal_depth,
                            };
                            prop_assert_eq!(CapabilityPriorityRanker.rank(&summary), capability);
                        }
                    }
                }
            }
        }
    }

    mod scheduler_policy {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn preserves_capacity_and_ranker_fields(cap_raw in 1usize..=1024) {
                    if let Ok(cap) = Capacity::try_new(cap_raw) {
                        let policy = SchedulerPolicy::new(cap, CapabilityPriorityRanker);
                        prop_assert_eq!(policy.capacity(), cap);
                        prop_assert_eq!(policy.ranker(), &CapabilityPriorityRanker);
                    }
                }
            }
        }

        mod capacity {
            use super::*;

            proptest! {
                #[test]
                fn matches_initial_capacity(cap_raw in 1usize..=1024) {
                    if let Ok(cap) = Capacity::try_new(cap_raw) {
                        let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                        prop_assert_eq!(policy.capacity().as_usize(), cap_raw);
                    }
                }
            }
        }

        mod ranker {
            use super::*;

            proptest! {
                #[test]
                fn returns_exact_ranker_reference(cap_raw in 1usize..=1024) {
                    if let Ok(cap) = Capacity::try_new(cap_raw) {
                        let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                        prop_assert_eq!(policy.ranker(), &CausalFifoRanker);
                    }
                }
            }
        }
    }
}
