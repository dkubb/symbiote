//! Pure read-only `Scheduler` ranking, submission planning, and prefix verification
//! over [`symbiote_kernel::ExecutionView`].

use symbiote_kernel::{CreatedJobSummary, JobId};

use crate::policy::Ranker;

/// Rank `Created` `Job` summaries into a deterministic total submission order.
///
/// Orders entries by ascending `(ranker.rank(job), job.causal_depth, job.job_id)`.
/// Because distinct `Job`s carry distinct `JobId`s, the resulting `Vec<JobId>`
/// is invariant to input slice permutation and replay order.
#[must_use]
pub fn rank_created_jobs<R: Ranker>(jobs: &[CreatedJobSummary], ranker: &R) -> Vec<JobId> {
    let mut keyed: Vec<(R::Key, &CreatedJobSummary)> =
        jobs.iter().map(|job| (ranker.rank(job), job)).collect();
    keyed.sort_by(|(lhs_key, lhs_job), (rhs_key, rhs_job)| {
        lhs_key
            .cmp(rhs_key)
            .then_with(|| lhs_job.causal_depth.cmp(&rhs_job.causal_depth))
            .then_with(|| lhs_job.job_id.cmp(&rhs_job.job_id))
    });
    keyed.into_iter().map(|(_, job)| job.job_id).collect()
}

#[cfg(test)]
mod tests {
    use symbiote_event_log::CausalDepth;
    use symbiote_kernel::{
        CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID,
    };
    use symbiote_petri::TransitionId;

    use super::rank_created_jobs;
    use crate::policy::{CapabilityPriorityRanker, CausalFifoRanker, Ranker};

    fn summary(job_id: u64, capability: u16, depth: u32) -> CreatedJobSummary {
        CreatedJobSummary {
            job_id: JobId::try_new(job_id).unwrap_or(JobId::const_new::<1>()),
            scope: ROOT_SCOPE_ID,
            revision: INITIAL_REVISION_ID,
            transition: TransitionId::const_new::<1>(),
            capability: CapabilityId::try_new(capability).unwrap_or(CapabilityId::const_new::<1>()),
            causal_depth: CausalDepth::try_new(depth).unwrap_or(CausalDepth::ZERO),
        }
    }

    struct ReverseCapabilityRanker;

    impl Ranker for ReverseCapabilityRanker {
        type Key = core::cmp::Reverse<CapabilityId>;

        fn rank(&self, job: &CreatedJobSummary) -> Self::Key {
            core::cmp::Reverse(job.capability)
        }
    }

    mod rank_created_jobs {
        use super::*;

        #[test]
        fn returns_empty_vec_for_empty_slice() {
            assert_eq!(rank_created_jobs(&[], &CausalFifoRanker), Vec::new());
        }

        #[test]
        fn breaks_ties_by_causal_depth_then_job_id_regardless_of_input_order() {
            let j1 = summary(10, 5, 2);
            let j2 = summary(4, 2, 1);
            let j3 = summary(2, 9, 1);
            let j4 = summary(7, 1, 2);
            let expected = vec![j3.job_id, j2.job_id, j4.job_id, j1.job_id];

            assert_eq!(rank_created_jobs(&[j1, j2, j3, j4], &CausalFifoRanker), expected);
            assert_eq!(rank_created_jobs(&[j4, j3, j2, j1], &CausalFifoRanker), expected);
            assert_eq!(rank_created_jobs(&[j2, j1, j4, j3], &CausalFifoRanker), expected);
        }

        #[test]
        fn orders_by_ranker_key_before_causal_depth_and_job_id() {
            let j1 = summary(1, 3, 0);
            let j2 = summary(5, 1, 4);
            let j3 = summary(2, 1, 4);
            let j4 = summary(9, 1, 2);

            assert_eq!(
                rank_created_jobs(&[j1, j2, j3, j4], &CapabilityPriorityRanker),
                vec![j4.job_id, j3.job_id, j2.job_id, j1.job_id]
            );
            assert_eq!(
                rank_created_jobs(&[j1, j2, j3, j4], &ReverseCapabilityRanker),
                vec![j1.job_id, j4.job_id, j3.job_id, j2.job_id]
            );
        }
    }
}

#[cfg(test)]
mod proptests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use symbiote_event_log::CausalDepth;
    use symbiote_kernel::{
        CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID,
    };
    use symbiote_petri::TransitionId;

    use super::rank_created_jobs;
    use crate::policy::{CapabilityPriorityRanker, CausalFifoRanker};

    mod rank_created_jobs {
        use super::*;

        proptest! {
            #[test]
            fn is_permutation_invariant_and_strictly_ordered(
                entries in prop::collection::vec((1u16..=4, 0u32..=4), 0..=12),
                rotation in 0usize..=12,
            ) {
                let mut summaries = Vec::with_capacity(entries.len());
                let mut by_id = BTreeMap::new();
                for (idx, (cap_raw, depth_raw)) in entries.into_iter().enumerate() {
                    let job_raw = (idx as u64) + 1;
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
                        let _ = by_id.insert(job_id, summary);
                        summaries.push(summary);
                    }
                }

                let mut reversed = summaries.clone();
                reversed.reverse();
                let mut rotated = summaries.clone();
                if !rotated.is_empty() {
                    let shift = rotation % rotated.len();
                    rotated.rotate_left(shift);
                }

                let fifo_a = rank_created_jobs(&summaries, &CausalFifoRanker);
                let fifo_b = rank_created_jobs(&reversed, &CausalFifoRanker);
                let fifo_c = rank_created_jobs(&rotated, &CausalFifoRanker);
                prop_assert_eq!(&fifo_a, &fifo_b);
                prop_assert_eq!(&fifo_a, &fifo_c);
                for pair in fifo_a.windows(2) {
                    if let (Some(lhs), Some(rhs)) = (by_id.get(&pair[0]), by_id.get(&pair[1])) {
                        prop_assert!((lhs.causal_depth, lhs.job_id) < (rhs.causal_depth, rhs.job_id));
                    }
                }

                let cap_a = rank_created_jobs(&summaries, &CapabilityPriorityRanker);
                let cap_b = rank_created_jobs(&reversed, &CapabilityPriorityRanker);
                let cap_c = rank_created_jobs(&rotated, &CapabilityPriorityRanker);
                prop_assert_eq!(&cap_a, &cap_b);
                prop_assert_eq!(&cap_a, &cap_c);
                for pair in cap_a.windows(2) {
                    if let (Some(lhs), Some(rhs)) = (by_id.get(&pair[0]), by_id.get(&pair[1])) {
                        prop_assert!(
                            (lhs.capability, lhs.causal_depth, lhs.job_id)
                                < (rhs.capability, rhs.causal_depth, rhs.job_id)
                        );
                    }
                }
            }
        }
    }
}
