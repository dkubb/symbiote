use symbiote_event_log::CausalDepth;
use symbiote_kernel::{CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID};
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
        session_id: symbiote_kernel::SessionId::const_new::<1>(),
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
            let policy = SchedulerPolicy::new(Capacity::const_new::<8>(), CapabilityPriorityRanker);
            assert_eq!(policy.ranker(), &CapabilityPriorityRanker);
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

            #[test]
            fn ranks_by_owning_session_id() {
                let mut a = sample_summary(
                    JobId::const_new::<1>(),
                    CapabilityId::const_new::<5>(),
                    CausalDepth::ZERO,
                );
                a.session_id = SessionId::const_new::<2>();
                let mut b = sample_summary(
                    JobId::const_new::<2>(),
                    CapabilityId::const_new::<1>(),
                    CausalDepth::ZERO,
                );
                b.session_id = SessionId::const_new::<1>();
                assert_eq!(SessionPriorityRanker.rank(&a), SessionId::const_new::<2>());
                assert_eq!(SessionPriorityRanker.rank(&b), SessionId::const_new::<1>());
                assert!(SessionPriorityRanker.rank(&b) < SessionPriorityRanker.rank(&a));
            }
        }
    }
}
