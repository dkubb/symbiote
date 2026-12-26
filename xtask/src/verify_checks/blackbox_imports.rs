//! Native `syn` AST ratchet enforcing public-API-only (`use <crate_name>::...;`)
//! imports inside `crates/*/tests/{unit,property}/` and `apps/*/tests/{unit,property}/`,
//! paired with an explicit shrinking allowlist for existing legacy white-box test files.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use syn::visit::{self, Visit};

use crate::collect_files;

use super::syn_helpers::{collect_item_use_bindings, is_inert_macro_path, unraw_ident};
use super::workspace::discover_package_dirs;

/// Shrinking allowlist of legacy `tests/unit/` and `tests/property/` files that
/// still rely on `super::`, `crate::`, or crate-private root imports under
/// `#[path]` test mounting.
///
/// `origin_task`: `T-VERIFY-BLACKBOX-UNIT-PROP-IMPORTS`.
/// `Revisit when:` `rust-test-isolator` supports external `[[test]]` unit and
/// property binaries for `TargetKind::Library` and
/// `T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS` migrates the workspace off `#[path]`.
pub(super) const BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST: &[&str] = &[
    "apps/symbiote/tests/property/babl_f.rs",
    "apps/symbiote/tests/property/backtest.rs",
    "apps/symbiote/tests/property/cli.rs",
    "apps/symbiote/tests/property/entry.rs",
    "apps/symbiote/tests/property/format.rs",
    "apps/symbiote/tests/property/gate_worker.rs",
    "apps/symbiote/tests/property/gates.rs",
    "apps/symbiote/tests/property/lib.rs",
    "apps/symbiote/tests/property/plan_runner.rs",
    "apps/symbiote/tests/property/provenance.rs",
    "apps/symbiote/tests/property/reconcile.rs",
    "apps/symbiote/tests/property/review.rs",
    "apps/symbiote/tests/property/session.rs",
    "apps/symbiote/tests/property/status.rs",
    "apps/symbiote/tests/property/telemetry.rs",
    "apps/symbiote/tests/property/watch.rs",
    "apps/symbiote/tests/unit/babl_f.rs",
    "apps/symbiote/tests/unit/backtest.rs",
    "apps/symbiote/tests/unit/cli.rs",
    "apps/symbiote/tests/unit/entry.rs",
    "apps/symbiote/tests/unit/format.rs",
    "apps/symbiote/tests/unit/gate_worker.rs",
    "apps/symbiote/tests/unit/gates.rs",
    "apps/symbiote/tests/unit/lib.rs",
    "apps/symbiote/tests/unit/plan_runner.rs",
    "apps/symbiote/tests/unit/provenance.rs",
    "apps/symbiote/tests/unit/reconcile.rs",
    "apps/symbiote/tests/unit/review.rs",
    "apps/symbiote/tests/unit/session.rs",
    "apps/symbiote/tests/unit/status.rs",
    "apps/symbiote/tests/unit/telemetry.rs",
    "apps/symbiote/tests/unit/watch.rs",
    "crates/symbiote-adapter-cli/tests/property/answer_rule.rs",
    "crates/symbiote-adapter-cli/tests/property/cgroup.rs",
    "crates/symbiote-adapter-cli/tests/property/env_policy.rs",
    "crates/symbiote-adapter-cli/tests/property/helper.rs",
    "crates/symbiote-adapter-cli/tests/property/orphans.rs",
    "crates/symbiote-adapter-cli/tests/property/provider.rs",
    "crates/symbiote-adapter-cli/tests/property/routing.rs",
    "crates/symbiote-adapter-cli/tests/property/run_limits.rs",
    "crates/symbiote-adapter-cli/tests/property/runner.rs",
    "crates/symbiote-adapter-cli/tests/property/unwinding.rs",
    "crates/symbiote-adapter-cli/tests/property/worker.rs",
    "crates/symbiote-adapter-cli/tests/unit/answer_rule.rs",
    "crates/symbiote-adapter-cli/tests/unit/cgroup.rs",
    "crates/symbiote-adapter-cli/tests/unit/env_policy.rs",
    "crates/symbiote-adapter-cli/tests/unit/helper.rs",
    "crates/symbiote-adapter-cli/tests/unit/input_writer.rs",
    "crates/symbiote-adapter-cli/tests/unit/orphans.rs",
    "crates/symbiote-adapter-cli/tests/unit/output_reader.rs",
    "crates/symbiote-adapter-cli/tests/unit/provider.rs",
    "crates/symbiote-adapter-cli/tests/unit/routing.rs",
    "crates/symbiote-adapter-cli/tests/unit/run_limits.rs",
    "crates/symbiote-adapter-cli/tests/unit/run_verdict.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/boxed_spawned_process.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/child_output_stream.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/liveness_policy.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/os_managed_child.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/os_process_control.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/panicking_ports.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/process_runner.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/process_spawner.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/select_contained_runner.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/shared_process_runner.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/spawn_in_cgroup_leaf.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/spawned_process.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/std_process_runner.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/std_process_runner_containment.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/std_process_runner_output_at_a_kill.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/std_process_runner_run.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/std_process_runner_spawner.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/std_spawned_process.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/threaded_process_handle.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/threaded_process_spawner.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/threaded_process_spawner_run_resource.rs",
    "crates/symbiote-adapter-cli/tests/unit/runner/threaded_process_spawner_spawner.rs",
    "crates/symbiote-adapter-cli/tests/unit/worker.rs",
    "crates/symbiote-adapter-cli/tests/unit/worker_second_ask.rs",
    "crates/symbiote-adapter-llm/tests/property/accounting.rs",
    "crates/symbiote-adapter-llm/tests/property/config.rs",
    "crates/symbiote-adapter-llm/tests/property/exchange_end.rs",
    "crates/symbiote-adapter-llm/tests/property/gateway.rs",
    "crates/symbiote-adapter-llm/tests/property/gemini.rs",
    "crates/symbiote-adapter-llm/tests/property/sse.rs",
    "crates/symbiote-adapter-llm/tests/property/transport.rs",
    "crates/symbiote-adapter-llm/tests/property/worker.rs",
    "crates/symbiote-adapter-llm/tests/unit/accounting.rs",
    "crates/symbiote-adapter-llm/tests/unit/config.rs",
    "crates/symbiote-adapter-llm/tests/unit/gateway.rs",
    "crates/symbiote-adapter-llm/tests/unit/gemini.rs",
    "crates/symbiote-adapter-llm/tests/unit/output_cover.rs",
    "crates/symbiote-adapter-llm/tests/unit/sse.rs",
    "crates/symbiote-adapter-llm/tests/unit/transport.rs",
    "crates/symbiote-adapter-llm/tests/unit/worker.rs",
    "crates/symbiote-atlas/tests/property/action.rs",
    "crates/symbiote-atlas/tests/property/catalog.rs",
    "crates/symbiote-atlas/tests/property/combinators.rs",
    "crates/symbiote-atlas/tests/property/id.rs",
    "crates/symbiote-atlas/tests/property/pattern.rs",
    "crates/symbiote-atlas/tests/property/routing.rs",
    "crates/symbiote-atlas/tests/property/sdlc.rs",
    "crates/symbiote-atlas/tests/unit/action.rs",
    "crates/symbiote-atlas/tests/unit/catalog.rs",
    "crates/symbiote-atlas/tests/unit/combinators.rs",
    "crates/symbiote-atlas/tests/unit/compact_codec.rs",
    "crates/symbiote-atlas/tests/unit/id.rs",
    "crates/symbiote-atlas/tests/unit/pattern.rs",
    "crates/symbiote-atlas/tests/unit/routing.rs",
    "crates/symbiote-atlas/tests/unit/sdlc.rs",
    "crates/symbiote-atlas/tests/unit/sdlc_test_support.rs",
    "crates/symbiote-context/tests/property/lib.rs",
    "crates/symbiote-context/tests/unit/lib.rs",
    "crates/symbiote-event-log/tests/property/lib.rs",
    "crates/symbiote-event-log/tests/property/log.rs",
    "crates/symbiote-event-log/tests/unit/causal_index.rs",
    "crates/symbiote-event-log/tests/unit/lib.rs",
    "crates/symbiote-event-log/tests/unit/log.rs",
    "crates/symbiote-kernel/tests/property/contributions.rs",
    "crates/symbiote-kernel/tests/property/domain.rs",
    "crates/symbiote-kernel/tests/property/proofs.rs",
    "crates/symbiote-kernel/tests/property/protocol.rs",
    "crates/symbiote-kernel/tests/property/sha256.rs",
    "crates/symbiote-kernel/tests/property/state.rs",
    "crates/symbiote-kernel/tests/unit/contributions.rs",
    "crates/symbiote-kernel/tests/unit/domain.rs",
    "crates/symbiote-kernel/tests/unit/job_rules.rs",
    "crates/symbiote-kernel/tests/unit/proofs.rs",
    "crates/symbiote-kernel/tests/unit/protocol.rs",
    "crates/symbiote-kernel/tests/unit/revisions.rs",
    "crates/symbiote-kernel/tests/unit/sha256.rs",
    "crates/symbiote-kernel/tests/unit/state.rs",
    "crates/symbiote-petri/tests/property/dense.rs",
    "crates/symbiote-petri/tests/property/fire.rs",
    "crates/symbiote-petri/tests/property/id.rs",
    "crates/symbiote-petri/tests/property/marking.rs",
    "crates/symbiote-petri/tests/property/net.rs",
    "crates/symbiote-petri/tests/property/port.rs",
    "crates/symbiote-petri/tests/property/proofs.rs",
    "crates/symbiote-petri/tests/property/siblings.rs",
    "crates/symbiote-petri/tests/property/splice.rs",
    "crates/symbiote-petri/tests/property/token.rs",
    "crates/symbiote-petri/tests/property/workflow.rs",
    "crates/symbiote-petri/tests/unit/dense.rs",
    "crates/symbiote-petri/tests/unit/id.rs",
    "crates/symbiote-petri/tests/unit/marking.rs",
    "crates/symbiote-petri/tests/unit/net.rs",
    "crates/symbiote-petri/tests/unit/port.rs",
    "crates/symbiote-petri/tests/unit/proofs.rs",
    "crates/symbiote-petri/tests/unit/siblings.rs",
    "crates/symbiote-petri/tests/unit/splice.rs",
    "crates/symbiote-petri/tests/unit/token.rs",
    "crates/symbiote-petri/tests/unit/workflow.rs",
    "crates/symbiote-plan/tests/property/compile.rs",
    "crates/symbiote-plan/tests/property/domain.rs",
    "crates/symbiote-plan/tests/property/graph.rs",
    "crates/symbiote-plan/tests/property/parser.rs",
    "crates/symbiote-plan/tests/property/proofs.rs",
    "crates/symbiote-plan/tests/unit/compile.rs",
    "crates/symbiote-plan/tests/unit/domain.rs",
    "crates/symbiote-plan/tests/unit/graph.rs",
    "crates/symbiote-plan/tests/unit/net_size.rs",
    "crates/symbiote-plan/tests/unit/parser.rs",
    "crates/symbiote-plan/tests/unit/proofs.rs",
    "crates/symbiote-provider-contract/tests/property/envelope.rs",
    "crates/symbiote-provider-contract/tests/property/prompt.rs",
    "crates/symbiote-provider-contract/tests/unit/envelope.rs",
    "crates/symbiote-provider-contract/tests/unit/prompt.rs",
    "crates/symbiote-runtime/tests/property/artifact_store.rs",
    "crates/symbiote-runtime/tests/property/babl_signal.rs",
    "crates/symbiote-runtime/tests/property/clock.rs",
    "crates/symbiote-runtime/tests/property/coordinator.rs",
    "crates/symbiote-runtime/tests/property/domain.rs",
    "crates/symbiote-runtime/tests/property/drain_wait.rs",
    "crates/symbiote-runtime/tests/property/env.rs",
    "crates/symbiote-runtime/tests/property/event_ledger.rs",
    "crates/symbiote-runtime/tests/property/event_store.rs",
    "crates/symbiote-runtime/tests/property/file_store.rs",
    "crates/symbiote-runtime/tests/property/file_store/artifact.rs",
    "crates/symbiote-runtime/tests/property/format_version.rs",
    "crates/symbiote-runtime/tests/property/producer.rs",
    "crates/symbiote-runtime/tests/property/refusal_limit.rs",
    "crates/symbiote-runtime/tests/property/soft_limit.rs",
    "crates/symbiote-runtime/tests/property/sync_probe.rs",
    "crates/symbiote-runtime/tests/property/temp_id.rs",
    "crates/symbiote-runtime/tests/property/worker.rs",
    "crates/symbiote-runtime/tests/unit/artifact_store.rs",
    "crates/symbiote-runtime/tests/unit/babl_signal.rs",
    "crates/symbiote-runtime/tests/unit/clock.rs",
    "crates/symbiote-runtime/tests/unit/coordinator.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/core.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/inject_guidance.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/lost_jobs.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/mark_in_doubt.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/multi_session.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/pause_admissions.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/pending_guidance.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/record_retry_evidence.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/recover.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/refusal_storage_limits.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/request_cancel.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/resolve_in_doubt_cancelled.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/resume_admissions.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/retry_job.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/run_salt.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/start_session.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/steering_state.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/tick.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/tick_drain_only.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/tick_with_mode.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/try_recover.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/try_recover_with_context_sink.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/try_recover_with_durable_contexts.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/try_with_run_salt.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/verify_worker_binding.rs",
    "crates/symbiote-runtime/tests/unit/coordinator/with_run_salt.rs",
    "crates/symbiote-runtime/tests/unit/domain.rs",
    "crates/symbiote-runtime/tests/unit/drain_wait.rs",
    "crates/symbiote-runtime/tests/unit/env.rs",
    "crates/symbiote-runtime/tests/unit/event_ledger.rs",
    "crates/symbiote-runtime/tests/unit/event_store.rs",
    "crates/symbiote-runtime/tests/unit/file_store.rs",
    "crates/symbiote-runtime/tests/unit/file_store/artifact.rs",
    "crates/symbiote-runtime/tests/unit/format_version.rs",
    "crates/symbiote-runtime/tests/unit/held_report.rs",
    "crates/symbiote-runtime/tests/unit/job_watch.rs",
    "crates/symbiote-runtime/tests/unit/producer.rs",
    "crates/symbiote-runtime/tests/unit/refusal_limit.rs",
    "crates/symbiote-runtime/tests/unit/rejected_reasons.rs",
    "crates/symbiote-runtime/tests/unit/report_cursors.rs",
    "crates/symbiote-runtime/tests/unit/soft_limit.rs",
    "crates/symbiote-runtime/tests/unit/sync_probe.rs",
    "crates/symbiote-runtime/tests/unit/temp_id.rs",
    "crates/symbiote-runtime/tests/unit/worker.rs",
    "crates/symbiote-scheduler/tests/property/domain.rs",
    "crates/symbiote-scheduler/tests/property/plan.rs",
    "crates/symbiote-scheduler/tests/property/policy.rs",
    "crates/symbiote-scheduler/tests/property/proofs.rs",
    "crates/symbiote-scheduler/tests/unit/domain.rs",
    "crates/symbiote-scheduler/tests/unit/plan.rs",
    "crates/symbiote-scheduler/tests/unit/policy.rs",
    "crates/symbiote-scheduler/tests/unit/proofs.rs",
    "crates/symbiote-sim/tests/property/adapter_chaos.rs",
    "crates/symbiote-sim/tests/property/babl_telemetry.rs",
    "crates/symbiote-sim/tests/property/boundary_chaos.rs",
    "crates/symbiote-sim/tests/property/concurrent_adapter_chaos.rs",
    "crates/symbiote-sim/tests/property/deep_hierarchy.rs",
    "crates/symbiote-sim/tests/property/env_policy_chaos.rs",
    "crates/symbiote-sim/tests/property/fault.rs",
    "crates/symbiote-sim/tests/property/file_store_chaos.rs",
    "crates/symbiote-sim/tests/property/generator.rs",
    "crates/symbiote-sim/tests/property/guarded_branching.rs",
    "crates/symbiote-sim/tests/property/multi_session_chaos.rs",
    "crates/symbiote-sim/tests/property/nested_terminal_chaos.rs",
    "crates/symbiote-sim/tests/property/oracle.rs",
    "crates/symbiote-sim/tests/property/plan_atlas_tracks.rs",
    "crates/symbiote-sim/tests/property/plan_chaos.rs",
    "crates/symbiote-sim/tests/property/plan_gate_loop_chaos.rs",
    "crates/symbiote-sim/tests/property/ports.rs",
    "crates/symbiote-sim/tests/property/power_loss.rs",
    "crates/symbiote-sim/tests/property/process_control_chaos.rs",
    "crates/symbiote-sim/tests/property/rng.rs",
    "crates/symbiote-sim/tests/property/runtime_edge_tracks.rs",
    "crates/symbiote-sim/tests/property/scenario.rs",
    "crates/symbiote-sim/tests/property/scheduler_stress.rs",
    "crates/symbiote-sim/tests/property/store.rs",
    "crates/symbiote-sim/tests/property/sweep.rs",
    "crates/symbiote-sim/tests/property/tier0_models.rs",
    "crates/symbiote-sim/tests/property/worker.rs",
    "crates/symbiote-sim/tests/unit/adapter_chaos.rs",
    "crates/symbiote-sim/tests/unit/babl_telemetry.rs",
    "crates/symbiote-sim/tests/unit/boundary_chaos.rs",
    "crates/symbiote-sim/tests/unit/concurrent_adapter_chaos.rs",
    "crates/symbiote-sim/tests/unit/deep_hierarchy.rs",
    "crates/symbiote-sim/tests/unit/env_policy_chaos.rs",
    "crates/symbiote-sim/tests/unit/fault.rs",
    "crates/symbiote-sim/tests/unit/file_store_chaos.rs",
    "crates/symbiote-sim/tests/unit/generator.rs",
    "crates/symbiote-sim/tests/unit/guarded_branching.rs",
    "crates/symbiote-sim/tests/unit/multi_session_chaos.rs",
    "crates/symbiote-sim/tests/unit/nested_terminal_chaos.rs",
    "crates/symbiote-sim/tests/unit/oracle.rs",
    "crates/symbiote-sim/tests/unit/plan_atlas_tracks.rs",
    "crates/symbiote-sim/tests/unit/plan_chaos.rs",
    "crates/symbiote-sim/tests/unit/plan_gate_loop_chaos.rs",
    "crates/symbiote-sim/tests/unit/ports.rs",
    "crates/symbiote-sim/tests/unit/power_loss.rs",
    "crates/symbiote-sim/tests/unit/process_control_chaos.rs",
    "crates/symbiote-sim/tests/unit/rng.rs",
    "crates/symbiote-sim/tests/unit/runtime_edge_tracks.rs",
    "crates/symbiote-sim/tests/unit/scenario.rs",
    "crates/symbiote-sim/tests/unit/scheduler_stress.rs",
    "crates/symbiote-sim/tests/unit/store.rs",
    "crates/symbiote-sim/tests/unit/sweep.rs",
    "crates/symbiote-sim/tests/unit/tier0_models.rs",
    "crates/symbiote-sim/tests/unit/worker.rs",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WhiteBoxImportViolation {
    pub(super) line: usize,
    pub(super) detail: String,
}

struct ImportCheckCtx<'a> {
    crate_ident: &'a str,
    private_lib_items: &'a BTreeSet<String>,
}

/// Enforce public-API-only imports across every `.rs` file under
/// `crates/*/tests/{unit,property}/` and `apps/*/tests/{unit,property}/`,
/// permitting only legacy files recorded in [`BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST`]
/// and failing closed whenever an allowlisted file is clean or missing so the
/// allowlist strictly shrinks over time.
pub(crate) fn check_blackbox_unit_prop_imports(repo_root: &Path) -> Result<(), String> {
    check_blackbox_unit_prop_imports_with(repo_root, BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST)
}

pub(super) fn check_blackbox_unit_prop_imports_with(
    repo_root: &Path,
    allowlist: &[&str],
) -> Result<(), String> {
    validate_sorted_unique_allowlist(allowlist)?;
    let allowlist_set: BTreeSet<&str> = allowlist.iter().copied().collect();
    let mut seen_violating_allowlisted: BTreeSet<String> = BTreeSet::new();
    let mut violations: Vec<String> = Vec::new();
    let mut stale: Vec<String> = Vec::new();

    for root in ["crates", "apps"] {
        let packages = discover_package_dirs(&repo_root.join(root))?;
        for (pkg_name, pkg_dir) in packages {
            let crate_ident = pkg_name.replace('-', "_");
            let private_lib_items = collect_private_lib_root_items(&pkg_dir)?;
            let ctx =
                ImportCheckCtx { crate_ident: &crate_ident, private_lib_items: &private_lib_items };
            for subdir in ["unit", "property"] {
                let test_dir = pkg_dir.join("tests").join(subdir);
                if !test_dir.is_dir() {
                    continue;
                }
                let mut files = Vec::new();
                collect_files(&test_dir, &mut files)?;
                files.sort();
                for file in files {
                    if file.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                        continue;
                    }
                    let rel = file
                        .strip_prefix(repo_root)
                        .unwrap_or(&file)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let content = fs::read_to_string(&file)
                        .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
                    let found = find_whitebox_import_in_source(&content, &ctx).map_err(|err| {
                        format!(
                            "failed to parse `{}` for black-box import check: {err}",
                            file.display()
                        )
                    })?;
                    match (found, allowlist_set.contains(rel.as_str())) {
                        (Some(_), true) => {
                            let _ = seen_violating_allowlisted.insert(rel);
                        }
                        (Some(v), false) => {
                            violations.push(format!(
                                "{rel}:{}: forbidden white-box {} (use public `{}::...` imports)",
                                v.line, v.detail, crate_ident
                            ));
                        }
                        (None, true) => {
                            stale.push(format!(
                                "stale `BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST` entry `{rel}` no longer contains white-box imports and must be removed"
                            ));
                        }
                        (None, false) => {}
                    }
                }
            }
        }
    }

    for &entry in allowlist {
        if !seen_violating_allowlisted.contains(entry)
            && !stale.iter().any(|msg| msg.contains(&format!("`{entry}`")))
        {
            stale.push(format!(
                "stale `BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST` entry `{entry}` does not match any existing `tests/{{unit,property}}/` file and must be removed"
            ));
        }
    }

    if !violations.is_empty() {
        return Err(format!(
            "white-box imports found in `tests/{{unit,property}}/` (use public `<crate_name>::...;` imports):\n  {}",
            violations.join("\n  ")
        ));
    }

    if !stale.is_empty() {
        return Err(stale.join("\n"));
    }

    Ok(())
}

fn validate_sorted_unique_allowlist(allowlist: &[&str]) -> Result<(), String> {
    for pair in allowlist.windows(2) {
        if pair[0] >= pair[1] {
            return Err(format!(
                "`BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST` must be strictly sorted without duplicates (`{}` >= `{}`)",
                pair[0], pair[1]
            ));
        }
    }
    Ok(())
}

fn item_visibility_and_ident(item: &syn::Item) -> Option<(&syn::Visibility, String)> {
    match item {
        syn::Item::Mod(i) => Some((&i.vis, unraw_ident(&i.ident))),
        syn::Item::Fn(i) => Some((&i.vis, unraw_ident(&i.sig.ident))),
        syn::Item::Struct(i) => Some((&i.vis, unraw_ident(&i.ident))),
        syn::Item::Enum(i) => Some((&i.vis, unraw_ident(&i.ident))),
        syn::Item::Trait(i) => Some((&i.vis, unraw_ident(&i.ident))),
        syn::Item::Type(i) => Some((&i.vis, unraw_ident(&i.ident))),
        syn::Item::Const(i) => Some((&i.vis, unraw_ident(&i.ident))),
        syn::Item::Static(i) => Some((&i.vis, unraw_ident(&i.ident))),
        _ => None,
    }
}

fn collect_private_lib_root_items(pkg_dir: &Path) -> Result<BTreeSet<String>, String> {
    let lib_rs = pkg_dir.join("src/lib.rs");
    if !lib_rs.is_file() {
        return Ok(BTreeSet::new());
    }
    let content = fs::read_to_string(&lib_rs)
        .map_err(|err| format!("failed to read `{}`: {err}", lib_rs.display()))?;
    let parsed = syn::parse_file(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", lib_rs.display()))?;

    let mut public_names = BTreeSet::new();
    let mut private_names = BTreeSet::new();
    for item in &parsed.items {
        if let Some((vis, name)) = item_visibility_and_ident(item) {
            if matches!(vis, syn::Visibility::Public(_)) {
                let _ = public_names.insert(name);
            } else {
                let _ = private_names.insert(name);
            }
        } else if let syn::Item::Use(item_use) = item
            && matches!(item_use.vis, syn::Visibility::Public(_))
        {
            for binding in collect_item_use_bindings(std::iter::once(item)) {
                if let Some(local) = binding.local_name {
                    let _ = public_names.insert(local);
                }
            }
        }
    }
    private_names.retain(|name| !public_names.contains(name));
    Ok(private_names)
}

#[cfg(test)]
pub(super) fn find_whitebox_import(
    source: &str,
    crate_ident: &str,
    private_lib_items: &BTreeSet<String>,
) -> Result<Option<WhiteBoxImportViolation>, String> {
    let ctx = ImportCheckCtx { crate_ident, private_lib_items };
    find_whitebox_import_in_source(source, &ctx)
}

fn find_whitebox_import_in_source(
    source: &str,
    ctx: &ImportCheckCtx<'_>,
) -> Result<Option<WhiteBoxImportViolation>, String> {
    let parsed = syn::parse_file(source).map_err(|err| format!("invalid Rust syntax: {err}"))?;
    let mut visitor = BlackboxImportVisitor { ctx, mod_depth: 0, violation: None };
    visitor.visit_file(&parsed);
    Ok(visitor.violation)
}

struct BlackboxImportVisitor<'a> {
    ctx: &'a ImportCheckCtx<'a>,
    mod_depth: usize,
    violation: Option<WhiteBoxImportViolation>,
}

impl<'ast> Visit<'ast> for BlackboxImportVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if self.violation.is_some() {
            return;
        }
        if let Some((_, items)) = &node.content {
            self.mod_depth += 1;
            for item in items {
                self.visit_item(item);
                if self.violation.is_some() {
                    break;
                }
            }
            self.mod_depth -= 1;
        }
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        if self.violation.is_some() {
            return;
        }
        self.violation = check_item_use(node, self.mod_depth, self.ctx);
    }

    fn visit_vis_restricted(&mut self, _node: &'ast syn::VisRestricted) {}

    fn visit_path(&mut self, node: &'ast syn::Path) {
        if self.violation.is_some() {
            return;
        }
        if let Some(v) = check_syn_path(node, self.mod_depth, self.ctx) {
            self.violation = Some(v);
            return;
        }
        visit::visit_path(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        if self.violation.is_some() {
            return;
        }
        if let Some(v) = check_syn_path(&node.path, self.mod_depth, self.ctx) {
            self.violation = Some(v);
            return;
        }
        if !is_inert_macro_path(&node.path) {
            self.violation = scan_macro_tokens(node.tokens.clone(), self.mod_depth, self.ctx);
        }
    }
}

fn check_segments(
    segments: &[String],
    leading_colon: bool,
    line: usize,
    mod_depth: usize,
    ctx: &ImportCheckCtx<'_>,
    kind: &str,
) -> Option<WhiteBoxImportViolation> {
    let first = segments.first()?.as_str();
    if !leading_colon {
        if first == "crate" {
            return Some(WhiteBoxImportViolation { line, detail: format!("{kind} `crate::...`") });
        }
        if first == "super" {
            let super_count = segments.iter().take_while(|seg| seg.as_str() == "super").count();
            if super_count > mod_depth {
                return Some(WhiteBoxImportViolation {
                    line,
                    detail: format!(
                        "{kind} `{}` escaping test module",
                        "super::".repeat(super_count)
                    ),
                });
            }
        }
    }
    if first == ctx.crate_ident
        && let Some(second) = segments.get(1)
        && ctx.private_lib_items.contains(second)
    {
        return Some(WhiteBoxImportViolation {
            line,
            detail: format!(
                "{kind} `{}::{second}` accessing private crate root item",
                ctx.crate_ident
            ),
        });
    }
    None
}

fn check_item_use(
    item_use: &syn::ItemUse,
    mod_depth: usize,
    ctx: &ImportCheckCtx<'_>,
) -> Option<WhiteBoxImportViolation> {
    let mut prefix = Vec::new();
    check_use_tree(&item_use.tree, item_use.leading_colon.is_some(), &mut prefix, mod_depth, ctx)
}

fn check_use_tree(
    tree: &syn::UseTree,
    leading_colon: bool,
    prefix: &mut Vec<String>,
    mod_depth: usize,
    ctx: &ImportCheckCtx<'_>,
) -> Option<WhiteBoxImportViolation> {
    match tree {
        syn::UseTree::Path(path_node) => {
            prefix.push(unraw_ident(&path_node.ident));
            let res = check_use_tree(&path_node.tree, leading_colon, prefix, mod_depth, ctx);
            drop(prefix.pop());
            res
        }
        syn::UseTree::Name(name_node) => {
            prefix.push(unraw_ident(&name_node.ident));
            let res = check_segments(
                prefix,
                leading_colon,
                name_node.ident.span().start().line,
                mod_depth,
                ctx,
                "import",
            );
            drop(prefix.pop());
            res
        }
        syn::UseTree::Rename(rename_node) => {
            prefix.push(unraw_ident(&rename_node.ident));
            let res = check_segments(
                prefix,
                leading_colon,
                rename_node.ident.span().start().line,
                mod_depth,
                ctx,
                "import",
            );
            drop(prefix.pop());
            res
        }
        syn::UseTree::Glob(glob_node) => check_segments(
            prefix,
            leading_colon,
            glob_node.star_token.span.start().line,
            mod_depth,
            ctx,
            "import",
        ),
        syn::UseTree::Group(group) => {
            for item in &group.items {
                if let Some(v) = check_use_tree(item, leading_colon, prefix, mod_depth, ctx) {
                    return Some(v);
                }
            }
            None
        }
    }
}

fn check_syn_path(
    path: &syn::Path,
    mod_depth: usize,
    ctx: &ImportCheckCtx<'_>,
) -> Option<WhiteBoxImportViolation> {
    let segments: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let line = path.segments.first().map_or(1, |seg| seg.ident.span().start().line);
    check_segments(&segments, path.leading_colon.is_some(), line, mod_depth, ctx, "path")
}

fn is_double_colon(tts: &[TokenTree], pos: usize) -> bool {
    matches!(
        (tts.get(pos), tts.get(pos + 1)),
        (Some(TokenTree::Punct(p1)), Some(TokenTree::Punct(p2)))
            if p1.as_char() == ':' && p1.spacing() == Spacing::Joint && p2.as_char() == ':'
    )
}

fn count_super_chain(tts: &[TokenTree], start: usize) -> (usize, usize) {
    let mut count = 0usize;
    let mut idx = start;
    while let Some(TokenTree::Ident(id)) = tts.get(idx)
        && unraw_ident(id) == "super"
        && is_double_colon(tts, idx + 1)
    {
        count += 1;
        idx += 3;
    }
    (count, idx)
}

fn scan_macro_tokens(
    tokens: TokenStream,
    mod_depth: usize,
    ctx: &ImportCheckCtx<'_>,
) -> Option<WhiteBoxImportViolation> {
    let tts: Vec<TokenTree> = tokens.into_iter().collect();
    let mut i = 0;
    while i < tts.len() {
        match &tts[i] {
            TokenTree::Ident(id) if unraw_ident(id) == "pub" => {
                if matches!(
                    tts.get(i + 1),
                    Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis
                ) {
                    i += 2;
                    continue;
                }
            }
            TokenTree::Ident(id) if matches!(unraw_ident(id).as_str(), "stringify" | "concat") => {
                if matches!(tts.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
                    && matches!(tts.get(i + 2), Some(TokenTree::Group(_)))
                {
                    i += 3;
                    continue;
                }
            }
            TokenTree::Ident(id) if unraw_ident(id) == "mod" => {
                if matches!(tts.get(i + 1), Some(TokenTree::Ident(_)))
                    && let Some(TokenTree::Group(g)) = tts.get(i + 2)
                    && g.delimiter() == Delimiter::Brace
                {
                    if let Some(v) = scan_macro_tokens(g.stream(), mod_depth + 1, ctx) {
                        return Some(v);
                    }
                    i += 3;
                    continue;
                }
            }
            TokenTree::Ident(id) if unraw_ident(id) == "use" => {
                if let Some(semi_rel) = tts[i + 1..]
                    .iter()
                    .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 1 + semi_rel;
                    let stmt: TokenStream = tts[i..=end].iter().cloned().collect();
                    if let Ok(item_use) = syn::parse2::<syn::ItemUse>(stmt)
                        && let Some(v) = check_item_use(&item_use, mod_depth, ctx)
                    {
                        return Some(v);
                    }
                    i = end + 1;
                    continue;
                }
            }
            TokenTree::Ident(id) if is_double_colon(&tts, i + 1) => {
                let first = unraw_ident(id);
                let line = id.span().start().line;
                if first == "crate" {
                    return Some(WhiteBoxImportViolation {
                        line,
                        detail: "path `crate::...`".to_owned(),
                    });
                }
                if first == "super" {
                    let (super_count, next_i) = count_super_chain(&tts, i);
                    if super_count > mod_depth {
                        return Some(WhiteBoxImportViolation {
                            line,
                            detail: format!(
                                "path `{}` escaping test module",
                                "super::".repeat(super_count)
                            ),
                        });
                    }
                    i = next_i;
                    continue;
                }
                if first == ctx.crate_ident
                    && let Some(TokenTree::Ident(second)) = tts.get(i + 3)
                {
                    let seg = unraw_ident(second);
                    if ctx.private_lib_items.contains(&seg) {
                        return Some(WhiteBoxImportViolation {
                            line,
                            detail: format!(
                                "path `{}::{seg}` accessing private crate root item",
                                ctx.crate_ident
                            ),
                        });
                    }
                }
            }
            TokenTree::Group(g) => {
                if let Some(v) = scan_macro_tokens(g.stream(), mod_depth, ctx) {
                    return Some(v);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/blackbox_imports.rs"]
mod proptests;
