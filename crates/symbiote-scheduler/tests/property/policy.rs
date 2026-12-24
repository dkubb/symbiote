use proptest::prelude::*;
use symbiote_event_log::CausalDepth;
use symbiote_kernel::{CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID};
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
                    depth_raw_a in 0u16..=10_000,
                    depth_raw_b in 0u16..=10_000,
                ) {
                    if let (
                        Some(job_a),
                        Some(job_b),
                        Some(cap_a),
                        Some(cap_b),
                        Ok(depth_a),
                        Ok(depth_b),
                    ) = (
                        JobId::try_from_u64(job_raw_a),
                        JobId::try_from_u64(job_raw_b),
                        CapabilityId::try_from_u16(cap_raw_a),
                        CapabilityId::try_from_u16(cap_raw_b),
                        CausalDepth::try_new(depth_raw_a),
                        CausalDepth::try_new(depth_raw_b),
                    ) {
                        let first = CreatedJobSummary {
                            job_id: job_a,
                            session_id: symbiote_kernel::SessionId::const_new::<1>(),
                            scope: ROOT_SCOPE_ID,
                            revision: INITIAL_REVISION_ID,
                            transition: TransitionId::const_new::<1>(),
                            capability: cap_a,
                            causal_depth: depth_a,
                        };
                        let second = CreatedJobSummary {
                            job_id: job_b,
                            session_id: symbiote_kernel::SessionId::const_new::<1>(),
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
                    depth_raw in 0u16..=10_000,
                ) {
                    if let (Some(job_id), Some(capability), Ok(causal_depth)) = (
                        JobId::try_from_u64(job_raw),
                        CapabilityId::try_from_u16(cap_raw),
                        CausalDepth::try_new(depth_raw),
                    ) {
                        let summary = CreatedJobSummary {
                            job_id,
                            session_id: symbiote_kernel::SessionId::const_new::<1>(),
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
                if let Some(cap) = Capacity::try_from_usize(cap_raw) {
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
                if let Some(cap) = Capacity::try_from_usize(cap_raw) {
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
                if let Some(cap) = Capacity::try_from_usize(cap_raw) {
                    let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                    prop_assert_eq!(policy.ranker(), &CausalFifoRanker);
                }
            }
        }
    }
}

mod session_priority_ranker {
    use symbiote_kernel::SessionId;

    use crate::SessionPriorityRanker;

    use super::*;

    mod ranker {
        use super::*;

        mod rank {
            use super::*;

            proptest! {
                #[test]
                fn returns_exact_owning_session_id(
                    job_raw in 1u64..=10_000,
                    sess_raw in 1u64..=10_000,
                    cap_raw in 1u16..=65_535,
                    depth_raw in 0u16..=10_000,
                ) {
                    if let (Some(job_id), Some(session_id), Some(capability), Ok(causal_depth)) = (
                        JobId::try_from_u64(job_raw),
                        SessionId::try_from_u64(sess_raw),
                        CapabilityId::try_from_u16(cap_raw),
                        CausalDepth::try_new(depth_raw),
                    ) {
                        let summary = CreatedJobSummary {
                            job_id,
                            session_id,
                            scope: ROOT_SCOPE_ID,
                            revision: INITIAL_REVISION_ID,
                            transition: TransitionId::const_new::<1>(),
                            capability,
                            causal_depth,
                        };
                        prop_assert_eq!(SessionPriorityRanker.rank(&summary), session_id);
                    }
                }
            }
        }
    }
}
