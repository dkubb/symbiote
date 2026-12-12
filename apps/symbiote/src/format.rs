//! Human-readable and JSON formatters for `demo`, `dst`, `schema`, and `run` outputs.

use core::fmt::Write as _;

use serde_json::{Value, json};
use symbiote_adapter_cli::provider_response_json_schema;
use symbiote_kernel::ScopeRollup;
use symbiote_sim::{SimReport, SimSeed};

use crate::cli::OutputFormat;
use crate::session::SessionSummary;

fn scope_rollup_json(rollup: &[ScopeRollup]) -> Vec<Value> {
    rollup
        .iter()
        .map(|scope| {
            json!({
                "scope_id": scope.scope_id.as_u64(),
                "parent": scope.parent.map(symbiote_kernel::ScopeInstanceId::as_u64),
                "revision": scope.revision.as_u64(),
                "open_jobs": scope.open_jobs,
                "completed_jobs": scope.completed_jobs,
                "output_state": scope.output_state.as_str(),
                "drain_state": scope.drain_state.as_str(),
            })
        })
        .collect()
}

fn demo_report_json_value(report: &SimReport) -> Value {
    json!({
        "seed": report.seed.as_u64(),
        "ticks": report.ticks,
        "accepted_events": report.accepted_events,
        "rejected_events": report.rejected_events,
        "splices_admitted": report.splices_admitted,
        "splices_rejected": report.splices_rejected,
        "retries_executed": report.retries_executed,
        "crashes_recovered": report.crashes_recovered,
        "store_faults_recovered": report.store_faults_recovered,
        "cancel_races_tested": report.cancel_races_tested,
        "confluence_trials_passed": report.confluence_trials_passed,
        "scope_rollup": scope_rollup_json(&report.scope_rollup),
        "final_context": report.final_context_items,
    })
}

fn append_scope_rollup_lines(out: &mut String, rollup: &[ScopeRollup]) {
    let _ = writeln!(out, "scope_rollup:");
    for scope in rollup {
        let parent = scope.parent.map_or_else(|| "root".to_owned(), |id| id.as_u64().to_string());
        let _ = writeln!(
            out,
            "  - scope={} parent={} revision={} open_jobs={} completed_jobs={} output={} drain={}",
            scope.scope_id.as_u64(),
            parent,
            scope.revision.as_u64(),
            scope.open_jobs,
            scope.completed_jobs,
            scope.output_state.as_str(),
            scope.drain_state.as_str(),
        );
    }
}

/// Format a single `demo` [`SimReport`] according to [`OutputFormat`].
#[must_use]
pub fn format_demo_report(report: &SimReport, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        return format!("{:#}", demo_report_json_value(report));
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Hierarchical WorkflowNet Splice Demo");
    let _ = writeln!(out, "seed: {}", report.seed.as_u64());
    let _ = writeln!(out, "ticks: {}", report.ticks);
    let _ = writeln!(out, "accepted_events: {}", report.accepted_events);
    let _ = writeln!(out, "rejected_events: {}", report.rejected_events);
    let _ = writeln!(out, "splices_admitted: {}", report.splices_admitted);
    let _ = writeln!(out, "splices_rejected: {}", report.splices_rejected);
    let _ = writeln!(out, "retries_executed: {}", report.retries_executed);
    let _ = writeln!(out, "crashes_recovered: {}", report.crashes_recovered);
    let _ = writeln!(out, "store_faults_recovered: {}", report.store_faults_recovered);
    let _ = writeln!(out, "cancel_races_tested: {}", report.cancel_races_tested);
    let _ = writeln!(out, "confluence_trials_passed: {}", report.confluence_trials_passed);
    append_scope_rollup_lines(&mut out, &report.scope_rollup);
    let _ = write!(out, "final_context: [{}]", report.final_context_items.join(", "));
    out
}

/// Format a completed multi-seed `dst` sweep according to [`OutputFormat`].
#[must_use]
pub fn format_dst_reports(
    start_seed: SimSeed,
    reports: &[SimReport],
    format: OutputFormat,
) -> String {
    let start_seed_u64 = start_seed.as_u64();
    let total_ticks: usize = reports.iter().map(|r| r.ticks).sum();
    let total_accepted: usize = reports.iter().map(|r| r.accepted_events).sum();
    let total_rejected: usize = reports.iter().map(|r| r.rejected_events).sum();
    let total_splices: usize = reports.iter().map(|r| r.splices_admitted).sum();
    let total_splices_rejected: usize = reports.iter().map(|r| r.splices_rejected).sum();
    let total_retries: usize = reports.iter().map(|r| r.retries_executed).sum();
    let total_crashes: usize = reports.iter().map(|r| r.crashes_recovered).sum();
    let total_store_faults: usize = reports.iter().map(|r| r.store_faults_recovered).sum();
    let total_cancel_races: usize = reports.iter().map(|r| r.cancel_races_tested).sum();
    let total_confluence_trials: usize = reports.iter().map(|r| r.confluence_trials_passed).sum();

    if format == OutputFormat::Json {
        let per_seed: Vec<Value> = reports.iter().map(demo_report_json_value).collect();
        let value = json!({
            "start_seed": start_seed_u64,
            "seeds_executed": reports.len(),
            "oracle_failures": 0,
            "total_ticks": total_ticks,
            "total_accepted_events": total_accepted,
            "total_rejected_events": total_rejected,
            "total_splices_admitted": total_splices,
            "total_splices_rejected": total_splices_rejected,
            "total_retries_executed": total_retries,
            "total_crashes_recovered": total_crashes,
            "total_store_faults_recovered": total_store_faults,
            "total_cancel_races_tested": total_cancel_races,
            "total_confluence_trials_passed": total_confluence_trials,
            "reports": per_seed,
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote DST Chaos Sweep");
    let _ = writeln!(out, "start_seed: {start_seed_u64}");
    let _ = writeln!(out, "seeds_executed: {}", reports.len());
    let _ = writeln!(out, "oracle_failures: 0");
    let _ = writeln!(out, "total_ticks: {total_ticks}");
    let _ = writeln!(out, "total_accepted_events: {total_accepted}");
    let _ = writeln!(out, "total_rejected_events: {total_rejected}");
    let _ = writeln!(out, "total_splices_admitted: {total_splices}");
    let _ = writeln!(out, "total_splices_rejected: {total_splices_rejected}");
    let _ = writeln!(out, "total_retries_executed: {total_retries}");
    let _ = writeln!(out, "total_crashes_recovered: {total_crashes}");
    let _ = writeln!(out, "total_store_faults_recovered: {total_store_faults}");
    let _ = writeln!(out, "total_cancel_races_tested: {total_cancel_races}");
    let _ = write!(out, "total_confluence_trials_passed: {total_confluence_trials}");
    out
}

/// Format a completed provider [`SessionSummary`] according to [`OutputFormat`].
#[must_use]
pub fn format_session_summary(summary: &SessionSummary, format: OutputFormat) -> String {
    if format == OutputFormat::Json {
        let value = json!({
            "provider": summary.provider.as_str(),
            "ticks": summary.ticks.into_inner(),
            "accepted_events": summary.accepted_events.into_inner(),
            "rejected_events": summary.rejected_events.into_inner(),
            "splices_admitted": summary.splices_admitted.into_inner(),
            "scope_rollup": scope_rollup_json(summary.scope_rollup.as_slice()),
            "final_context": summary.final_context.items(),
        });
        return format!("{value:#}");
    }

    let mut out = String::new();
    let _ = writeln!(out, "Symbiote Session Summary");
    let _ = writeln!(out, "provider: {}", summary.provider.as_str());
    let _ = writeln!(out, "ticks: {}", summary.ticks.into_inner());
    let _ = writeln!(out, "accepted_events: {}", summary.accepted_events.into_inner());
    let _ = writeln!(out, "rejected_events: {}", summary.rejected_events.into_inner());
    let _ = writeln!(out, "splices_admitted: {}", summary.splices_admitted.into_inner());
    append_scope_rollup_lines(&mut out, summary.scope_rollup.as_slice());
    let _ = write!(out, "final_context: [{}]", summary.final_context.items().join(", "));
    out
}

/// Format `symbiote_adapter_cli::provider_response_json_schema()` as pretty JSON.
#[must_use]
pub fn format_provider_schema() -> String {
    let schema = provider_response_json_schema();
    format!("{schema:#}")
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use symbiote_context::Context;
    use symbiote_kernel::{
        ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeInstanceId, ScopeOutputState, ScopeRollup,
    };
    use symbiote_sim::{FaultProfile, SimSeed, run_hierarchical_splice_demo, run_seed_sweep};

    use super::{
        format_demo_report, format_dst_reports, format_provider_schema, format_session_summary,
    };
    use crate::cli::{MaxTicks, OutputFormat, ProviderChoice};
    use crate::session::{EventCount, ScopeRollupList, SessionSummary};

    mod format_demo_report {
        use super::*;

        #[test]
        fn formats_human_readable_and_json_with_all_fields() {
            let report = run_hierarchical_splice_demo(1, FaultProfile::clean());
            assert!(report.is_ok());
            if let Ok(rep) = report {
                let text = format_demo_report(&rep, OutputFormat::Text);
                assert!(text.contains("seed: 1"));
                assert!(text.contains("splices_admitted: 2"));
                assert!(text.contains("splices_rejected: 0"));
                assert!(text.contains("store_faults_recovered: 0"));
                assert!(text.contains("confluence_trials_passed: 12"));
                assert!(text.contains("scope=1 parent=root"));
                assert!(text.contains("scope=2 parent=1"));
                assert!(text.contains("final_context: [goal, plan, remediate"));

                let json_str = format_demo_report(&rep, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    assert_eq!(val["seed"], 1);
                    assert_eq!(val["splices_admitted"], 2);
                    assert_eq!(val["splices_rejected"], 0);
                    assert_eq!(val["crashes_recovered"], 0);
                    assert_eq!(val["store_faults_recovered"], 0);
                    assert_eq!(val["retries_executed"], 0);
                    assert_eq!(val["confluence_trials_passed"], 12);
                    assert_eq!(val["scope_rollup"].as_array().map(Vec::len), Some(2));
                    assert_eq!(val["final_context"].as_array().map(Vec::len), Some(10));
                }
            }
        }
    }

    mod format_dst_reports {
        use super::*;

        #[test]
        fn formats_aggregated_sweep_summary_in_text_and_json() {
            let sweep = run_seed_sweep(1, 3, FaultProfile::chaos());
            assert!(sweep.is_ok());
            if let Ok(reports) = sweep {
                let text = format_dst_reports(SimSeed::new(1), &reports, OutputFormat::Text);
                assert!(text.contains("start_seed: 1"));
                assert!(text.contains("seeds_executed: 3"));
                assert!(text.contains("oracle_failures: 0"));
                assert!(text.contains("total_splices_admitted: 6"));
                assert!(text.contains("total_splices_rejected:"));
                assert!(text.contains("total_store_faults_recovered:"));

                let json_str = format_dst_reports(SimSeed::new(1), &reports, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    assert_eq!(val["start_seed"], 1);
                    assert_eq!(val["seeds_executed"], 3);
                    assert_eq!(val["oracle_failures"], 0);
                    assert_eq!(val["total_splices_admitted"], 6);
                    assert!(val["total_splices_rejected"].is_u64());
                    assert!(val["total_store_faults_recovered"].is_u64());
                    assert_eq!(val["reports"].as_array().map(Vec::len), Some(3));
                }
            }
        }
    }

    mod format_session_summary {
        use super::*;

        #[test]
        fn formats_provider_session_summary_in_text_and_json() {
            let final_context =
                Context::try_new(vec!["goal".to_owned(), "plan".to_owned(), "verify".to_owned()]);
            let scope_rollup = ScopeRollupList::try_new(vec![
                ScopeRollup {
                    scope_id: ROOT_SCOPE_ID,
                    parent: None,
                    revision: RevisionId::const_new::<2>(),
                    open_jobs: 0,
                    completed_jobs: 2,
                    output_state: ScopeOutputState::Returned,
                    drain_state: ScopeDrainState::Drained,
                },
                ScopeRollup {
                    scope_id: ScopeInstanceId::const_new::<2>(),
                    parent: Some(ROOT_SCOPE_ID),
                    revision: RevisionId::const_new::<1>(),
                    open_jobs: 0,
                    completed_jobs: 1,
                    output_state: ScopeOutputState::Returned,
                    drain_state: ScopeDrainState::Drained,
                },
            ]);
            assert!(final_context.is_ok());
            assert!(scope_rollup.is_ok());
            if let (Ok(final_context), Ok(scope_rollup)) = (final_context, scope_rollup) {
                let summary = SessionSummary {
                    provider: ProviderChoice::OpenResponses,
                    ticks: MaxTicks::const_new::<9>(),
                    accepted_events: EventCount::const_new::<11>(),
                    rejected_events: EventCount::const_new::<1>(),
                    splices_admitted: EventCount::const_new::<1>(),
                    final_context,
                    scope_rollup,
                };

                let text = format_session_summary(&summary, OutputFormat::Text);
                assert!(text.contains("provider: openresponses"));
                assert!(text.contains("ticks: 9"));
                assert!(text.contains("splices_admitted: 1"));
                assert!(text.contains("scope=1 parent=root"));
                assert!(text.contains("scope=2 parent=1"));
                assert!(text.contains("final_context: [goal, plan, verify]"));

                let json_str = format_session_summary(&summary, OutputFormat::Json);
                let parsed = serde_json::from_str::<Value>(&json_str);
                assert!(parsed.is_ok());
                if let Ok(val) = parsed {
                    assert_eq!(val["provider"], "openresponses");
                    assert_eq!(val["ticks"], 9);
                    assert_eq!(val["accepted_events"], 11);
                    assert_eq!(val["rejected_events"], 1);
                    assert_eq!(val["splices_admitted"], 1);
                    assert_eq!(val["scope_rollup"].as_array().map(Vec::len), Some(2));
                }
            }
        }
    }

    mod format_provider_schema {
        use super::*;

        #[test]
        fn emits_pretty_json_object_schema_with_workflow_definitions() {
            let rendered = format_provider_schema();
            assert!(rendered.contains('\n'));
            let parsed = serde_json::from_str::<Value>(&rendered);
            assert!(parsed.is_ok());
            if let Ok(val) = parsed {
                assert_eq!(val["type"], "object");
                assert!(val["properties"]["outcome"].is_object());
                assert!(val["properties"]["context_delta"].is_object());
                assert!(val["$defs"].is_object());
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use serde_json::Value;
    use symbiote_context::Context;
    use symbiote_kernel::{
        ROOT_SCOPE_ID, RevisionId, ScopeDrainState, ScopeOutputState, ScopeRollup,
    };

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
}
