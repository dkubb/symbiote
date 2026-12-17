use proptest::prelude::*;
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID, ScopeInstanceId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::DispatchedJob;

use super::{
    CapabilityTaskRouter, SyntheticOutcome, TaskRoute, TaskRouteKey, render_routed_job_prompt,
    render_routed_job_prompt_for_profile,
};
use symbiote_provider_contract::{
    PromptText, ResponseSchemaProfile, render_job_prompt, render_job_prompt_for_profile,
};

mod task_route_key {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_scope_transition_and_capability_from_job(
            scope_raw in 1u64..=100,
            tr_raw in 1u16..=100,
            cap_raw in 1u16..=100,
        ) {
            if let (Some(scope), Some(transition), Some(capability)) = (
                ScopeInstanceId::try_from_u64(scope_raw),
                TransitionId::try_from_u16(tr_raw),
                CapabilityId::try_from_u16(cap_raw),
            ) {
                let key = TaskRouteKey::new(scope, transition, capability);
                prop_assert_eq!(key.scope(), scope);
                prop_assert_eq!(key.transition(), transition);
                prop_assert_eq!(key.capability(), capability);

                let job = DispatchedJob {
                    job_id: JobId::const_new::<1>(),
                    scope,
                    transition,
                    input: EffectiveInput::new(capability, Context::<String>::empty()),
                    deadline_epoch_ms: None,
                };
                prop_assert_eq!(TaskRouteKey::for_job(&job), key);
                if scope == ROOT_SCOPE_ID {
                    prop_assert_eq!(TaskRouteKey::root(transition, capability), key);
                }
            }
        }
    }
}

mod capability_task_router {
    use super::*;

    proptest! {
        #[test]
        fn get_for_job_matches_if_and_only_if_scope_transition_and_capability_match(
            route_tr in 1u16..=8,
            route_cap in 1u16..=8,
            job_scope in 1u64..=4,
            job_tr in 1u16..=8,
            job_cap in 1u16..=8,
        ) {
            if let (Some(r_tr), Some(r_cap), Some(j_scope), Some(j_tr), Some(j_cap)) = (
                TransitionId::try_from_u16(route_tr),
                CapabilityId::try_from_u16(route_cap),
                ScopeInstanceId::try_from_u64(job_scope),
                TransitionId::try_from_u16(job_tr),
                CapabilityId::try_from_u16(job_cap),
            ) {
                let mut router = CapabilityTaskRouter::new();
                let route = TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>()));
                prop_assert_eq!(router.insert(TaskRouteKey::root(r_tr, r_cap), route.clone()), Ok(None));

                let job = DispatchedJob {
                    job_id: JobId::const_new::<1>(),
                    scope: j_scope,
                    transition: j_tr,
                    input: EffectiveInput::new(j_cap, Context::<String>::empty()),
                    deadline_epoch_ms: None,
                };
                let should_match =
                    j_scope == ROOT_SCOPE_ID && j_tr == r_tr && j_cap == r_cap;
                prop_assert_eq!(router.get_for_job(&job), should_match.then_some(&route));
            }
        }
    }
}

mod render_routed_job_prompt {
    use super::*;

    proptest! {
        #[test]
        fn always_preserves_base_prompt_suffix_and_custom_instructions(
            cap in 1u16..=u16::MAX,
            custom_raw in "[A-Za-z0-9 _.:/-]{1,64}",
        ) {
            if let (Some(cap_id), Ok(custom)) =
                (CapabilityId::try_from_u16(cap), PromptText::try_new(custom_raw.clone()))
            {
                let job = DispatchedJob {
                    job_id: JobId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(cap_id, Context::empty()),
                    deadline_epoch_ms: None,
                };
                let base = render_job_prompt(&job, &[]);
                let routed = render_routed_job_prompt(&job, &[], Some(&custom));
                prop_assert!(routed.contains(&custom_raw));
                prop_assert!(routed.ends_with(&base));
                prop_assert_eq!(render_routed_job_prompt(&job, &[], None), base);
            }
        }
    }
}

mod render_routed_job_prompt_for_profile {
    use super::*;

    proptest! {
        #[test]
        fn preserves_profile_base_suffix_and_custom_instructions(
            cap in 1u16..=u16::MAX,
            profile_idx in 0usize..2,
            custom_raw in "[A-Za-z0-9 _.:/-]{1,64}",
        ) {
            if let (Some(cap_id), Ok(custom)) =
                (CapabilityId::try_from_u16(cap), PromptText::try_new(custom_raw.clone()))
            {
                let profile = ResponseSchemaProfile::members()[profile_idx];
                let job = DispatchedJob {
                    job_id: JobId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(cap_id, Context::empty()),
                    deadline_epoch_ms: None,
                };
                let base = render_job_prompt_for_profile(&job, &[], profile);
                let routed =
                    render_routed_job_prompt_for_profile(&job, &[], Some(&custom), profile);
                prop_assert!(routed.contains(&custom_raw));
                prop_assert!(routed.ends_with(&base));
                prop_assert_eq!(
                    render_routed_job_prompt_for_profile(&job, &[], None, profile),
                    base
                );
            }
        }
    }
}
