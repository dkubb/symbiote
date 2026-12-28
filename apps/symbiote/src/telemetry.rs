//! Tier 5 composition-root telemetry wiring over `symbiote-babl-runner` and
//! [`FileSignalLogStore`].

use std::path::Path;

use symbiote_babl::GitOid;
pub use symbiote_babl_runner::telemetry::{
    CostBudgetMicros, DEFAULT_MAX_COST_MICROS, DEFAULT_MAX_DEFERRED_SIGNALS,
    DEFAULT_MAX_LATENCY_MS, DEFAULT_MAX_TOTAL_TOKENS, DeferredSignalLimit, JobTelemetrySample,
    LatencyBudgetMs, OperationalSignalKind, RunPlanTelemetryEmitter, SignalLogOpenFailureKind,
    SignalSinkMode, TelemetryBudget, TokenBudgetLimit, build_operational_signal_event,
    classify_open_failure, is_provider_parse_rejection, operational_signal_stratum,
    operational_signal_subgraph, operational_signal_subgraph_spec, operational_signal_target_layer,
    persist_soft_limit_crossings_with_store, sanitize_signal_summary, write_soft_limit_warnings,
    write_unsaved_signals_warning,
};
use symbiote_context::ContextStore;
use symbiote_kernel::ExecutionView;
use symbiote_runtime::{
    BABL_SIGNAL_LOG_FILE_NAME, BablSignalLogError, BoundedResourceKind, EventLogSoftLimitObserver,
    FileSignalLogStore, SignalLogStore, SoftLimitCrossing, observe_execution_soft_limits,
    observe_resource_soft_limit, resolve_commit_oid,
};

use crate::plan_runner::WorkerTelemetryEvent;
use crate::provenance::probe_git_head_oid;

/// Resolve the Git HEAD commit OID for `dir` when present, falling back to the
/// validated zero-padded fallback [`GitOid`].
#[must_use]
pub fn resolve_telemetry_commit_oid(dir: Option<&Path>) -> Option<GitOid> {
    let probed = dir.and_then(probe_git_head_oid);
    resolve_commit_oid(probed.as_ref().map(crate::provenance::GitCommitOid::as_str))
}

/// Convert a [`WorkerTelemetryEvent`] into a pure [`JobTelemetrySample`].
#[must_use]
pub fn worker_telemetry_to_sample(event: &WorkerTelemetryEvent) -> JobTelemetrySample {
    JobTelemetrySample {
        job_id: event.job_id,
        elapsed_ms: event.elapsed_ms,
        total_tokens: event.token_usage.map_or(0, |u| u.total_tokens().as_u64()),
        cost_micros: event.cost_micros.map_or(0, symbiote_adapter_llm::CostMicros::as_u64),
    }
}

/// Open a durable [`RunPlanTelemetryEmitter`] backed by [`FileSignalLogStore`] at `path`.
///
/// # Errors
///
/// Returns [`BablSignalLogError`] if opening, locking, or replaying `path` fails.
pub fn open_durable_telemetry_emitter(
    path: impl AsRef<Path>,
    commit_oid: GitOid,
    budget: TelemetryBudget,
) -> Result<RunPlanTelemetryEmitter, BablSignalLogError> {
    FileSignalLogStore::open(path)
        .map(|store| RunPlanTelemetryEmitter::from_store(Box::new(store), commit_oid, budget))
}

/// Construct a [`RunPlanTelemetryEmitter`] bound lazily to `<state_dir>/babl_signals.jsonl`
/// when `state_dir` is `Some`, or an in-memory emitter when `None`.
#[must_use]
pub fn for_state_dir_telemetry_emitter(
    state_dir: Option<&Path>,
    commit_oid: GitOid,
    budget: TelemetryBudget,
) -> RunPlanTelemetryEmitter {
    match state_dir {
        Some(dir) => {
            let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
            RunPlanTelemetryEmitter::lazy_with_opener(
                Box::new(move || {
                    FileSignalLogStore::open(&log_path)
                        .map(|store| Box::new(store) as Box<dyn SignalLogStore>)
                }),
                commit_oid,
                budget,
            )
        }
        None => RunPlanTelemetryEmitter::in_memory(commit_oid, budget),
    }
}

/// Persist non-empty soft-limit crossings to `path` via [`FileSignalLogStore`].
///
/// # Errors
///
/// Returns [`BablSignalLogError`] if opening, locking, or appending fails.
pub fn persist_soft_limit_crossings(
    path: &Path,
    commit_oid: GitOid,
    crossings: &[SoftLimitCrossing],
) -> Result<(), BablSignalLogError> {
    if crossings.is_empty() {
        return Ok(());
    }
    let store = FileSignalLogStore::open(path)?;
    persist_soft_limit_crossings_with_store(Box::new(store), commit_oid, crossings)
}

fn persist_soft_limit_crossings_or_warn(
    path: &Path,
    commit_oid: GitOid,
    crossings: &[SoftLimitCrossing],
    warning_sink: &mut dyn std::io::Write,
) {
    if let Err(err) = persist_soft_limit_crossings(path, commit_oid, crossings) {
        let unsaved = u64::try_from(crossings.len()).unwrap_or(u64::MAX);
        write_unsaved_signals_warning(unsaved, &err, warning_sink);
    }
}

/// Observe execution soft-limit crossings through [`EventLogSoftLimitObserver`],
/// emitting human-readable warnings to `warning_sink` and persisting any observed
/// crossings into `<state_dir>/babl_signals.jsonl` when `state_dir` is `Some`.
///
/// If persisting soft-limit crossings fails, writes one warning to `warning_sink`
/// reporting the failure reason and unsaved crossing count.
pub fn observe_execution_soft_limits_with_log(
    state_dir: Option<&Path>,
    view: ExecutionView<'_>,
    contexts: &ContextStore<String>,
    warning_sink: &mut dyn std::io::Write,
) {
    let _ = resolve_telemetry_commit_oid(state_dir).map(|commit_oid| {
        let mut observer = EventLogSoftLimitObserver::in_memory(commit_oid.clone());
        observe_execution_soft_limits(
            &mut observer,
            view,
            contexts.len(),
            contexts.max_payload_bytes(),
        );
        symbiote_adapter_cli::observe_orphans(&mut observer);
        let crossings = observer.crossings();
        write_soft_limit_warnings(&crossings, warning_sink);
        if let Some(dir) = state_dir {
            persist_soft_limit_crossings_or_warn(
                &dir.join(BABL_SIGNAL_LOG_FILE_NAME),
                commit_oid,
                &crossings,
                warning_sink,
            );
        }
    });
}

/// Observe stored per-job refusal soft-limit crossings through [`EventLogSoftLimitObserver`],
/// emitting human-readable warnings to `warning_sink` and persisting any observed
/// crossing into `<state_dir>/babl_signals.jsonl` when `state_dir` is `Some`.
///
/// If persisting soft-limit crossings fails, writes one warning to `warning_sink`
/// reporting the failure reason and unsaved crossing count.
pub fn observe_refusal_soft_limit_with_log(
    state_dir: Option<&Path>,
    max_stored_refusals_of_job: usize,
    warning_sink: &mut dyn std::io::Write,
) {
    let _ = resolve_telemetry_commit_oid(state_dir).map(|commit_oid| {
        let mut observer = EventLogSoftLimitObserver::in_memory(commit_oid.clone());
        observe_resource_soft_limit(
            &mut observer,
            BoundedResourceKind::StoredRefusalsOfJob,
            max_stored_refusals_of_job,
        );
        let crossings = observer.crossings();
        write_soft_limit_warnings(&crossings, warning_sink);
        if let Some(dir) = state_dir {
            persist_soft_limit_crossings_or_warn(
                &dir.join(BABL_SIGNAL_LOG_FILE_NAME),
                commit_oid,
                &crossings,
                warning_sink,
            );
        }
    });
}

#[cfg(test)]
#[path = "../tests/unit/telemetry.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/telemetry.rs"]
mod proptests;
