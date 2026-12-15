use proptest::prelude::*;
use serde_json::Value;
use symbiote_context::Context;
use symbiote_kernel::{ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeOutputState, ScopeRollup};

use super::format_session_summary;
use crate::cli::{MaxTicks, OutputFormat, ProviderChoice};
use crate::session::{EventCount, ScopeRollupList, SessionSummary};

mod format_session_summary {
    use super::*;

    proptest! {
        #[test]
        fn json_output_always_parses_and_preserves_counts_and_context(
            provider_idx in 0usize..3,
            ticks in 1usize..500,
            accepted in 1usize..500,
            rejected in 0usize..50,
            splices in 0usize..10,
            items in prop::collection::vec("[a-zA-Z0-9_-]{1,12}", 1..=6),
        ) {
            let provider = ProviderChoice::members()[provider_idx];
            if let (
                Ok(ticks_dom),
                Ok(accepted_dom),
                Ok(rejected_dom),
                Ok(splices_dom),
                Ok(final_context),
                Ok(scope_rollup),
            ) = (
                MaxTicks::try_new(ticks),
                EventCount::try_new(accepted),
                EventCount::try_new(rejected),
                EventCount::try_new(splices),
                Context::try_new(items.clone()),
                ScopeRollupList::try_new(vec![ScopeRollup {
                    scope_id: ROOT_SCOPE_ID,
                    parent: None,
                    revision: RevisionId::const_new::<1>(),
                    open_jobs: 0,
                    completed_jobs: 2,
                    output_state: ScopeOutputState::Returned,
                    drain_state: ScopeDrainState::Drained,
                }]),
            ) {
                let summary = SessionSummary {
                    provider,
                    ticks: ticks_dom,
                    accepted_events: accepted_dom,
                    rejected_events: rejected_dom,
                    splices_admitted: splices_dom,
                    final_context,
                    scope_rollup,
                };
                let json_str = format_session_summary(&summary, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                prop_assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    prop_assert_eq!(val["provider"].as_str(), Some(provider.as_str()));
                    prop_assert_eq!(val["ticks"].as_u64(), Some(ticks as u64));
                    prop_assert_eq!(val["accepted_events"].as_u64(), Some(accepted as u64));
                    prop_assert_eq!(val["rejected_events"].as_u64(), Some(rejected as u64));
                    prop_assert_eq!(val["splices_admitted"].as_u64(), Some(splices as u64));
                    let parsed_items: Vec<String> = val["final_context"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect();
                    prop_assert_eq!(parsed_items, items);
                }
            }
        }
    }
}
