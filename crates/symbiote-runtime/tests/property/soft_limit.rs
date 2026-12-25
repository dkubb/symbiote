use proptest::prelude::*;
use symbiote_atlas::sequence;
use symbiote_context::ContextId;
use symbiote_event_log::{EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, RevisionId, SessionId,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use verin::ClosedSet as _;

use super::{
    BoundedResourceKind, NoopSoftLimitObserver, RecordingSoftLimitObserver, SoftLimitCrossing,
    SoftLimitObserver as _, observe_custom_soft_limit, observe_execution_soft_limits,
    observe_resource_soft_limit,
};

mod soft_limit {
    use super::*;

    proptest! {
        #[test]
        fn check_custom_and_recording_observer_enforce_bounds_and_monotonic_max(
            kind_idx in 0usize..7,
            delta_a in 1u32..=16,
            delta_b in 1u32..=16,
            hard_limit in 0u32..=20,
            usage in 0usize..=24,
        ) {
            let kind = BoundedResourceKind::members()[kind_idx];
            prop_assert_eq!(kind.index(), kind_idx);
            prop_assert_eq!(BoundedResourceKind::verus_from_index(kind_idx), Some(kind));
            prop_assert_eq!(BoundedResourceKind::parse(kind.as_str()), Ok(kind));
            let soft = kind.expected_worst_case();
            let hard = kind.hard_ceiling();
            prop_assert!(soft > 0 && soft < hard);

            // Below/equal to soft limit and above hard limit yield None.
            prop_assert_eq!(SoftLimitCrossing::check(kind, soft), None);
            prop_assert_eq!(SoftLimitCrossing::check(kind, hard.saturating_add(1)), None);

            let obs_a = soft.saturating_add(delta_a.min(hard - soft));
            let obs_b = soft.saturating_add(delta_b.min(hard - soft));
            let c_a = SoftLimitCrossing::check(kind, obs_a);
            let c_b = SoftLimitCrossing::check(kind, obs_b);
            prop_assert!(c_a.is_some());
            prop_assert!(c_b.is_some());
            if let (Some(a), Some(b)) = (c_a, c_b) {
                prop_assert_eq!(a.resource(), kind);
                prop_assert_eq!(a.observed(), obs_a);
                prop_assert_eq!(a.soft_limit(), soft);
                prop_assert_eq!(a.hard_limit(), hard);
                prop_assert!(a.to_string().contains(kind.as_str()));

                let mut noop = NoopSoftLimitObserver;
                noop.observe_soft_limit(a);

                let mut rec = RecordingSoftLimitObserver::default();
                prop_assert!(rec.is_empty());
                prop_assert_eq!(rec.len(), 0);
                prop_assert_eq!(rec.get(kind), None);
                rec.observe_soft_limit(a);
                rec.observe_soft_limit(b);
                prop_assert!(!rec.is_empty());
                prop_assert_eq!(rec.len(), 1);
                let expected_max = obs_a.max(obs_b);
                prop_assert_eq!(rec.get(kind).map(SoftLimitCrossing::observed), Some(expected_max));
                prop_assert_eq!(rec.crossings().len(), 1);
            }

            // Custom soft-limit helper handles hard_limit <= 1 (soft_limit == 0) and valid crossings.
            let mut custom_rec = RecordingSoftLimitObserver::new();
            observe_custom_soft_limit(&mut custom_rec, kind, usage, hard_limit);
            let custom_soft = hard_limit / 2;
            let expected_crossed = custom_soft > 0
                && u32::try_from(usage).is_ok_and(|u| u > custom_soft && u <= hard_limit);
            prop_assert_eq!(custom_rec.get(kind).is_some(), expected_crossed);

            // Resource soft-limit helper emits iff usage in (soft, hard].
            let mut res_rec = RecordingSoftLimitObserver::new();
            observe_resource_soft_limit(&mut res_rec, kind, usize::try_from(obs_a).unwrap_or(0));
            prop_assert_eq!(res_rec.get(kind).map(SoftLimitCrossing::observed), Some(obs_a));
            let mut res_below = RecordingSoftLimitObserver::new();
            observe_resource_soft_limit(&mut res_below, kind, usize::try_from(soft).unwrap_or(0));
            prop_assert!(res_below.is_empty());
        }

        #[test]
        fn observe_execution_soft_limits_scans_root_workflows_and_continuations(
            context_entries in 32_768usize..=32_772,
            max_bytes in 1_048_575usize..=1_048_578,
        ) {
            // Build a workflow with a transition fanning out to 33 outputs (> 32 expected worst case).
            let p1 = PlaceId::const_new::<1>();
            let mut places = vec![p1];
            let mut outputs = Vec::new();
            for idx in 2u16..=34u16 {
                if let Some(p) = PlaceId::try_from_u16(idx) {
                    places.push(p);
                    outputs.push(p);
                }
            }
            if let (Ok(tr), Ok(cont_wf)) = (
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    outputs.clone(),
                    CapabilityId::const_new::<1>(),
                ),
                sequence(vec![CapabilityId::const_new::<2>()]),
            ) && let Ok(net) = PetriNet::try_new(places, vec![tr])
                && let Ok(wf) = WorkflowNet::try_new(net, p1, outputs[0], outputs[1..].to_vec())
            {
                let mut state = ExecutionState::new();
                let tag = GuardTag::const_new::<1>();
                let ctx = ContextId::const_new::<1>();
                if let Ok(e1) = EventId::try_new(1, 1) {
                    drop(state.apply(Proposal::new(
                        e1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ctx,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    )));
                }
                if let (Ok(e2), Ok(e3), Ok(e4), Ok(e5), Ok(e6)) = (
                    EventId::try_new(1, 2),
                    EventId::try_new(1, 3),
                    EventId::try_new(2, 1),
                    EventId::try_new(2, 2),
                    EventId::try_new(1, 4),
                ) {
                    let j1 = JobId::const_new::<1>();
                    drop(state.apply(Proposal::new(
                        e2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    )));
                    drop(state.apply(Proposal::new(
                        e3,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )));
                    drop(state.apply(Proposal::new(e4, Command::MarkRunning { job: j1 })));
                    drop(state.apply(Proposal::new(
                        e5,
                        Command::ReportSuccess {
                            job: j1,
                            outcome: tag,
                            output_context_id: ctx,
                            proposed_expansion: Some(cont_wf),
                        },
                    )));
                    drop(state.apply(Proposal::new(
                        e6,
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: e5,
                            new_revision: RevisionId::const_new::<2>(),
                        },
                    )));
                }
                let mut rec = RecordingSoftLimitObserver::new();
                observe_execution_soft_limits(&mut rec, state.view(), context_entries, max_bytes);
                prop_assert_eq!(
                    rec.get(BoundedResourceKind::TransitionOutputs).map(SoftLimitCrossing::observed),
                    Some(33)
                );
                prop_assert_eq!(
                    rec.get(BoundedResourceKind::ContextStoreEntries).is_some(),
                    context_entries > 32_769
                );
                prop_assert_eq!(
                    rec.get(BoundedResourceKind::ContextTotalBytes).is_some(),
                    max_bytes > 1_048_576
                );
            }
        }
    }
}
