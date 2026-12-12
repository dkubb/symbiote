//! Pure unlogged `Ranker` traits and `SchedulerPolicy` admission parameters.

use symbiote_kernel::{CapabilityId, CreatedJobSummary};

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

#[cfg(test)]
mod tests {
    use symbiote_event_log::CausalDepth;
    use symbiote_kernel::{
        CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID,
    };
    use symbiote_petri::TransitionId;

    use super::{CapabilityPriorityRanker, CausalFifoRanker, Ranker};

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
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_event_log::CausalDepth;
    use symbiote_kernel::{
        CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID,
    };
    use symbiote_petri::TransitionId;

    use super::{CapabilityPriorityRanker, CausalFifoRanker, Ranker};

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
}
