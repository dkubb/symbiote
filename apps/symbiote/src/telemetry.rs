//! Operational `run-plan` and session telemetry emitter recording `ClaimStatus::Observed`
//! `symbiote-babl` `SignalEvent`s into a local append-only `babl-f` JSONL causal log.
//!
//! Records four operational signal classes under `SignalSource::RunPlanTelemetry`:
//! - execution latency excursions beyond [`LatencyBudgetMs`],
//! - token and cost excursions beyond [`TokenBudgetLimit`] / [`CostBudgetMicros`],
//! - provider gateway and ACL parse rejections, and
//! - retry and `InDoubt` episodes,
//!
//! alongside `1x` soft-limit crossings emitted through [`EventLogSoftLimitObserver`] under
//! `SignalSource::SoftLimit`. Raw telemetry is structurally confined to
//! `ClaimStatus::Observed` and can never mutate specifications or policy automatically.

use core::num::NonZeroU32;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, WorkerProgressTelemetry};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, FormatVersion as BablFormatVersion, GitOid,
    LinkedTags, ObservationPayload, PreventionLayer, SignalBody, SignalEvent, SignalEventParams,
    SignalLog, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_context::ContextStore;
use symbiote_event_log::EventId;
use symbiote_kernel::{ExecutionView, Fact, FailureKind, JobId};
use symbiote_runtime::{
    BABL_SIGNAL_LOG_FILE_NAME, BablSignalLogError, BoundedResourceKind, ClockPort,
    EventLogSoftLimitObserver, FileSignalLogStore, MonotonicInstant,
    RUN_PLAN_TELEMETRY_PRODUCER_ID, SignalLogStore as _, SoftLimitCrossing, SoftLimitObserver as _,
    build_signal_subgraph, observe_execution_soft_limits, observe_resource_soft_limit,
    resolve_commit_oid,
};

use crate::plan_runner::WorkerTelemetryEvent;
use crate::provenance::probe_git_head_oid;
use crate::session::write_soft_limit_warnings;

/// Default execution latency threshold in milliseconds before emitting a latency excursion (`60_000` ms).
pub const DEFAULT_MAX_LATENCY_MS: u32 = 60_000;

/// Default per-job total token threshold before emitting a token/cost excursion (`200_000`).
pub const DEFAULT_MAX_TOTAL_TOKENS: u32 = 200_000;

/// Default per-job cost threshold in micro-USD before emitting a token/cost excursion (`1_000_000` = $1.00).
pub const DEFAULT_MAX_COST_MICROS: u32 = 1_000_000;

const MAX_SIGNAL_SUMMARY_BYTES: usize = 512;

/// Bounded positive per-job latency threshold in milliseconds (`1..=86_400_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout.
#[verin::domain(1..=86_400_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LatencyBudgetMs(NonZeroU32);

const _: () = assert!(
    core::mem::size_of::<Option<LatencyBudgetMs>>() == core::mem::size_of::<LatencyBudgetMs>()
);
const _: () = assert!(core::mem::size_of::<LatencyBudgetMs>() == core::mem::size_of::<u32>());

/// Bounded positive per-job total token threshold (`1..=100_000_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout.
#[verin::domain(1..=100_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TokenBudgetLimit(NonZeroU32);

const _: () = assert!(
    core::mem::size_of::<Option<TokenBudgetLimit>>() == core::mem::size_of::<TokenBudgetLimit>()
);
const _: () = assert!(core::mem::size_of::<TokenBudgetLimit>() == core::mem::size_of::<u32>());

/// Bounded positive per-job cost threshold in micro-USD (`1..=1_000_000_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout.
#[verin::domain(1..=1_000_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CostBudgetMicros(NonZeroU32);

const _: () = assert!(
    core::mem::size_of::<Option<CostBudgetMicros>>() == core::mem::size_of::<CostBudgetMicros>()
);
const _: () = assert!(core::mem::size_of::<CostBudgetMicros>() == core::mem::size_of::<u32>());

/// Closed four-variant classification of operational `run-plan` telemetry observations
/// emitted under `SignalSource::RunPlanTelemetry` as `ClaimStatus::Observed`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OperationalSignalKind {
    /// Job execution latency exceeded [`LatencyBudgetMs`].
    #[verin(wire = "latency_excursion")]
    LatencyExcursion,
    /// Job token usage or estimated cost exceeded [`TokenBudgetLimit`] or [`CostBudgetMicros`].
    #[verin(wire = "token_cost_excursion")]
    TokenCostExcursion,
    /// Provider output failed gateway or ACL response parsing.
    #[verin(wire = "provider_parse_rejection")]
    ProviderParseRejection,
    /// Job entered `InDoubt`, recorded retry safety evidence, or executed a retry.
    #[verin(wire = "retry_or_in_doubt")]
    RetryOrInDoubt,
}

verin::verus! {
    impl LatencyBudgetMs {
        /// Return the underlying latency threshold in milliseconds as `u32` (`1..=86_400_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 86_400_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying latency threshold widened to `u64`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 86_400_000,
        {
            self.as_u32() as u64
        }
    }

    impl TokenBudgetLimit {
        /// Return the underlying token threshold as `u32` (`1..=100_000_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 100_000_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying token threshold widened to `u64`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 100_000_000,
        {
            self.as_u32() as u64
        }
    }

    impl CostBudgetMicros {
        /// Return the underlying micro-USD cost threshold as `u32` (`1..=1_000_000_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 1_000_000_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying micro-USD cost threshold widened to `u64`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 1_000_000_000,
        {
            self.as_u32() as u64
        }
    }
}

/// Operational latency, token, and cost thresholds monitored by [`RunPlanTelemetryEmitter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TelemetryBudget {
    /// Maximum tolerated per-job latency before emitting [`OperationalSignalKind::LatencyExcursion`].
    pub max_latency_ms: LatencyBudgetMs,
    /// Maximum tolerated per-job total tokens before emitting [`OperationalSignalKind::TokenCostExcursion`].
    pub max_total_tokens: TokenBudgetLimit,
    /// Maximum tolerated per-job cost in micro-USD before emitting [`OperationalSignalKind::TokenCostExcursion`].
    pub max_cost_micros: CostBudgetMicros,
}

impl Default for TelemetryBudget {
    fn default() -> Self {
        Self {
            max_latency_ms: LatencyBudgetMs::const_new::<DEFAULT_MAX_LATENCY_MS>(),
            max_total_tokens: TokenBudgetLimit::const_new::<DEFAULT_MAX_TOTAL_TOKENS>(),
            max_cost_micros: CostBudgetMicros::const_new::<DEFAULT_MAX_COST_MICROS>(),
        }
    }
}

/// Return `true` iff `class` represents a provider output or ACL parse rejection.
#[inline]
#[must_use]
pub const fn is_provider_parse_rejection(class: CliFailureClass) -> bool {
    matches!(
        class,
        CliFailureClass::EmptyOutput
            | CliFailureClass::MalformedOutput
            | CliFailureClass::MissingAssistantText
            | CliFailureClass::ValidationRejected
    )
}

/// Return the owning workspace crates and declared Gherkin requirement tags for `kind`.
#[must_use]
pub const fn operational_signal_subgraph_spec(
    kind: OperationalSignalKind,
) -> (&'static [&'static str], &'static [&'static str]) {
    match kind {
        OperationalSignalKind::LatencyExcursion => {
            (&["symbiote", "symbiote-adapter-cli", "symbiote-runtime"], &["@BABL-10", "@APP-05"])
        }
        OperationalSignalKind::TokenCostExcursion => {
            (&["symbiote", "symbiote-adapter-llm", "symbiote-atlas"], &["@BABL-10", "@ALLM-01"])
        }
        OperationalSignalKind::ProviderParseRejection => (
            &[
                "symbiote",
                "symbiote-provider-contract",
                "symbiote-adapter-cli",
                "symbiote-adapter-llm",
            ],
            &["@BABL-10", "@PC-01"],
        ),
        OperationalSignalKind::RetryOrInDoubt => (
            &["symbiote", "symbiote-kernel", "symbiote-runtime"],
            &["@BABL-10", "@KERNEL-01", "@RT-01"],
        ),
    }
}

/// Return the validated owning [`AffectedCrates`] and [`LinkedTags`] subgraph for `kind`.
#[must_use]
pub fn operational_signal_subgraph(kind: OperationalSignalKind) -> (AffectedCrates, LinkedTags) {
    let (crates, tags) = operational_signal_subgraph_spec(kind);
    build_signal_subgraph(crates, tags)
}

/// Return the [`WorkStratum`] governed by `kind`.
#[inline]
#[must_use]
pub const fn operational_signal_stratum(kind: OperationalSignalKind) -> WorkStratum {
    match kind {
        OperationalSignalKind::LatencyExcursion | OperationalSignalKind::TokenCostExcursion => {
            WorkStratum::L1
        }
        OperationalSignalKind::ProviderParseRejection | OperationalSignalKind::RetryOrInDoubt => {
            WorkStratum::L2
        }
    }
}

/// Return the suggested [`PreventionLayer`] associated with `kind`.
#[inline]
#[must_use]
pub const fn operational_signal_target_layer(kind: OperationalSignalKind) -> PreventionLayer {
    match kind {
        OperationalSignalKind::ProviderParseRejection => PreventionLayer::BoundaryProof,
        OperationalSignalKind::LatencyExcursion
        | OperationalSignalKind::TokenCostExcursion
        | OperationalSignalKind::RetryOrInDoubt => PreventionLayer::Evaluation,
    }
}

/// Normalize arbitrary operational diagnostic text into a bounded single-line printable
/// [`SignalSummary`] (`1..=512` bytes).
#[must_use]
pub fn sanitize_signal_summary(raw: &str, fallback: &str) -> Option<SignalSummary> {
    let mut cleaned = String::new();
    for ch in raw.chars() {
        let mapped = if ch.is_control() { ' ' } else { ch };
        if cleaned.len() + mapped.len_utf8() > MAX_SIGNAL_SUMMARY_BYTES {
            break;
        }
        cleaned.push(mapped);
    }
    let trimmed = cleaned.trim();
    let candidate = if trimmed.is_empty() { fallback } else { trimmed };
    SignalSummary::try_new(candidate.to_owned()).ok()
}

/// Construct a validated `ClaimStatus::Observed`, `SignalSource::RunPlanTelemetry`
/// [`SignalEvent`] bound to the owning crate and requirement-tag subgraph for `kind`.
#[must_use]
pub fn build_operational_signal_event(
    kind: OperationalSignalKind,
    summary_text: &str,
    commit_oid: GitOid,
    causal_parents: CausalParents,
) -> Option<SignalEvent> {
    let (affected_crates, linked_tags) = operational_signal_subgraph(kind);
    sanitize_signal_summary(summary_text, kind.as_str()).and_then(|summary| {
        SignalEvent::try_new(SignalEventParams {
            format_version: BablFormatVersion::V1,
            source: SignalSource::RunPlanTelemetry,
            stratum: operational_signal_stratum(kind),
            status: ClaimStatus::Observed,
            commit_oid,
            affected_crates,
            linked_tags,
            causal_parents,
            body: SignalBody::Observation(ObservationPayload {
                summary,
                target_layer: Some(operational_signal_target_layer(kind)),
                witness: None,
            }),
        })
        .ok()
    })
}

/// Resolve the Git HEAD commit OID for `dir` when present, falling back to the
/// validated zero-padded fallback [`GitOid`].
#[must_use]
pub fn resolve_telemetry_commit_oid(dir: Option<&Path>) -> Option<GitOid> {
    let probed = dir.and_then(probe_git_head_oid);
    resolve_commit_oid(probed.as_ref().map(crate::provenance::GitCommitOid::as_str))
}

#[derive(Debug)]
enum TelemetrySignalSink {
    InMemory { log: SignalLog, next_seq: u64, last_event_id: Option<EventId> },
    LazyDurable { path: PathBuf, log: SignalLog, next_seq: u64, last_event_id: Option<EventId> },
    Durable(FileSignalLogStore),
}

/// Operational telemetry emitter recording `run-plan` latency excursions, token/cost
/// excursions, provider parse rejections, and retry/`InDoubt` episodes as
/// `ClaimStatus::Observed` `SignalSource::RunPlanTelemetry` `SignalEvent`s.
#[derive(Debug)]
pub struct RunPlanTelemetryEmitter {
    commit_oid: GitOid,
    budget: TelemetryBudget,
    producer: u16,
    job_started_at: BTreeMap<JobId, MonotonicInstant>,
    sink: TelemetrySignalSink,
    last_persist_error: Option<BablSignalLogError>,
}

impl RunPlanTelemetryEmitter {
    /// Construct an in-memory [`RunPlanTelemetryEmitter`] with explicit `commit_oid` and `budget`.
    #[must_use]
    pub fn in_memory(commit_oid: GitOid, budget: TelemetryBudget) -> Self {
        Self {
            commit_oid,
            budget,
            producer: RUN_PLAN_TELEMETRY_PRODUCER_ID,
            job_started_at: BTreeMap::new(),
            sink: TelemetrySignalSink::InMemory {
                log: SignalLog::with_defaults(),
                next_seq: 1,
                last_event_id: None,
            },
            last_persist_error: None,
        }
    }

    /// Open a durable [`RunPlanTelemetryEmitter`] appending directly to `path`.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if opening or replaying `path` fails.
    pub fn open(
        path: impl AsRef<Path>,
        commit_oid: GitOid,
        budget: TelemetryBudget,
    ) -> Result<Self, BablSignalLogError> {
        FileSignalLogStore::open(path)
            .map(|file_log| Self::from_file_log(file_log, commit_oid, budget))
    }

    /// Construct a durable [`RunPlanTelemetryEmitter`] from an already-opened [`FileSignalLogStore`].
    #[must_use]
    pub const fn from_file_log(
        file_log: FileSignalLogStore,
        commit_oid: GitOid,
        budget: TelemetryBudget,
    ) -> Self {
        Self {
            commit_oid,
            budget,
            producer: RUN_PLAN_TELEMETRY_PRODUCER_ID,
            job_started_at: BTreeMap::new(),
            sink: TelemetrySignalSink::Durable(file_log),
            last_persist_error: None,
        }
    }

    /// Construct an emitter bound to `<state_dir>/babl_signals.jsonl` (opened lazily on
    /// first emitted observation) when `state_dir` is `Some`, or in-memory when `None`.
    #[must_use]
    pub fn for_state_dir(
        state_dir: Option<&Path>,
        commit_oid: GitOid,
        budget: TelemetryBudget,
    ) -> Self {
        match state_dir {
            Some(dir) => Self {
                commit_oid,
                budget,
                producer: RUN_PLAN_TELEMETRY_PRODUCER_ID,
                job_started_at: BTreeMap::new(),
                sink: TelemetrySignalSink::LazyDurable {
                    path: dir.join(BABL_SIGNAL_LOG_FILE_NAME),
                    log: SignalLog::with_defaults(),
                    next_seq: 1,
                    last_event_id: None,
                },
                last_persist_error: None,
            },
            None => Self::in_memory(commit_oid, budget),
        }
    }

    /// Return the configured [`TelemetryBudget`].
    #[must_use]
    pub const fn budget(&self) -> TelemetryBudget {
        self.budget
    }

    /// Borrow the underlying causal [`SignalLog`].
    #[must_use]
    pub fn signal_log(&self) -> &SignalLog {
        match &self.sink {
            TelemetrySignalSink::InMemory { log, .. }
            | TelemetrySignalSink::LazyDurable { log, .. } => log,
            TelemetrySignalSink::Durable(file_log) => file_log.signal_log(),
        }
    }

    /// Return the most recent persistence error captured while appending to disk, if any.
    #[must_use]
    pub const fn last_persist_error(&self) -> Option<&BablSignalLogError> {
        self.last_persist_error.as_ref()
    }

    /// Evaluate a [`WorkerTelemetryEvent`] against configured latency, token, and cost
    /// thresholds and record any excursions as `ClaimStatus::Observed` signals.
    pub fn observe_worker_telemetry(&mut self, event: &WorkerTelemetryEvent) {
        let max_latency = self.budget.max_latency_ms.as_u64();
        if event.elapsed_ms > max_latency {
            let summary = format!(
                "run-plan latency excursion on job {}: elapsed {} ms exceeds budget {} ms",
                event.job_id.as_u64(),
                event.elapsed_ms,
                max_latency
            );
            self.emit_operational(OperationalSignalKind::LatencyExcursion, &summary);
        }

        let max_tokens = self.budget.max_total_tokens.as_u64();
        let max_cost = self.budget.max_cost_micros.as_u64();
        let total_tokens = event.token_usage.map_or(0, |u| u.total_tokens().as_u64());
        let cost_micros = event.cost_micros.map_or(0, symbiote_adapter_llm::CostMicros::as_u64);
        if total_tokens > max_tokens || cost_micros > max_cost {
            let summary = format!(
                "run-plan token/cost excursion on job {}: total_tokens {total_tokens} (budget {max_tokens}), cost_micros {cost_micros} (budget {max_cost})",
                event.job_id.as_u64()
            );
            self.emit_operational(OperationalSignalKind::TokenCostExcursion, &summary);
        }
    }

    /// Inspect an admitted [`Fact`] using `clock` for deterministic latency measurement
    /// and emit any operational telemetry observations.
    pub fn observe_fact_with_clock(
        &mut self,
        clock: &dyn ClockPort,
        fact: &Fact,
        failure_diagnostic: Option<&CliFailureDiagnostic>,
        completed_telemetry: Option<WorkerProgressTelemetry>,
    ) {
        self.observe_fact_at(clock.now(), fact, failure_diagnostic, completed_telemetry);
    }

    /// Inspect an admitted [`Fact`] at explicit monotonic instant `now` and emit any
    /// operational latency, parse-rejection, or retry/`InDoubt` observations.
    pub fn observe_fact_at(
        &mut self,
        now: MonotonicInstant,
        fact: &Fact,
        failure_diagnostic: Option<&CliFailureDiagnostic>,
        completed_telemetry: Option<WorkerProgressTelemetry>,
    ) {
        match fact {
            Fact::JobSubmitted { job, .. } => {
                let _ = self.job_started_at.insert(*job, now);
            }
            Fact::JobSucceeded { job, .. } | Fact::JobCancelled { job, .. } => {
                self.record_completion_latency(*job, now, completed_telemetry);
            }
            Fact::JobFailed { job, reason, .. } => {
                self.record_completion_latency(*job, now, completed_telemetry);
                if let Some(diag) = failure_diagnostic {
                    if is_provider_parse_rejection(diag.class()) {
                        let summary = format!(
                            "provider parse rejection on job {} ({}): {}",
                            job.as_u64(),
                            diag.class().as_str(),
                            diag.summary()
                        );
                        self.emit_operational(
                            OperationalSignalKind::ProviderParseRejection,
                            &summary,
                        );
                    }
                } else if *reason == FailureKind::ValidationRejected {
                    let summary = format!(
                        "provider parse rejection on job {} (validation_rejected)",
                        job.as_u64()
                    );
                    self.emit_operational(OperationalSignalKind::ProviderParseRejection, &summary);
                }
            }
            Fact::JobInDoubt { job, .. } => {
                let summary =
                    format!("retry/in-doubt episode on job {}: job entered in_doubt", job.as_u64());
                self.emit_operational(OperationalSignalKind::RetryOrInDoubt, &summary);
            }
            Fact::RetryEvidenceRecorded { job, .. } => {
                let summary = format!(
                    "retry/in-doubt episode on job {}: retry safety evidence recorded",
                    job.as_u64()
                );
                self.emit_operational(OperationalSignalKind::RetryOrInDoubt, &summary);
            }
            Fact::JobRetried { superseded, replacement, .. } => {
                let summary = format!(
                    "retry/in-doubt episode: job {} retried as replacement job {}",
                    superseded.as_u64(),
                    replacement.as_u64()
                );
                self.emit_operational(OperationalSignalKind::RetryOrInDoubt, &summary);
            }
            _ => {}
        }
    }

    fn record_completion_latency(
        &mut self,
        job: JobId,
        now: MonotonicInstant,
        completed_telemetry: Option<WorkerProgressTelemetry>,
    ) {
        let clock_elapsed = self
            .job_started_at
            .remove(&job)
            .map_or(0, |start| now.saturating_duration_since(start));
        let worker_elapsed = completed_telemetry.map_or(0, |t| t.elapsed_ms);
        let elapsed_ms = worker_elapsed.max(clock_elapsed);
        let event = WorkerTelemetryEvent {
            job_id: job,
            elapsed_ms,
            bytes_observed: completed_telemetry.map_or(0, |t| t.bytes_observed),
            token_usage: None,
            cost_micros: None,
        };
        self.observe_worker_telemetry(&event);
    }

    fn current_parents(&self) -> CausalParents {
        let last = match &self.sink {
            TelemetrySignalSink::InMemory { last_event_id, .. }
            | TelemetrySignalSink::LazyDurable { last_event_id, .. } => *last_event_id,
            TelemetrySignalSink::Durable(file_log) => file_log.last_event_for(self.producer),
        };
        CausalParents::try_new(last.into_iter().collect()).unwrap_or_default()
    }

    fn ensure_durable_opened(&mut self) {
        let path_opt = match &self.sink {
            TelemetrySignalSink::LazyDurable { path, .. } => Some(path.clone()),
            TelemetrySignalSink::InMemory { .. } | TelemetrySignalSink::Durable(_) => None,
        };
        if let Some(path) = path_opt {
            match FileSignalLogStore::open(&path) {
                Ok(file_log) => {
                    self.sink = TelemetrySignalSink::Durable(file_log);
                }
                Err(err) => {
                    self.last_persist_error = Some(err);
                }
            }
        }
    }

    fn emit_operational(&mut self, kind: OperationalSignalKind, summary: &str) {
        self.ensure_durable_opened();
        let parents = self.current_parents();
        let _ = build_operational_signal_event(kind, summary, self.commit_oid.clone(), parents)
            .map(|event| self.admit_event(event));
    }

    fn admit_event(&mut self, event: SignalEvent) {
        match &mut self.sink {
            TelemetrySignalSink::InMemory { log, next_seq, last_event_id }
            | TelemetrySignalSink::LazyDurable { log, next_seq, last_event_id, .. } => {
                let _ = EventId::try_new(self.producer, *next_seq).ok().and_then(|id| {
                    log.admit(id, event).ok().map(|accepted| {
                        *last_event_id = Some(accepted.id());
                        *next_seq = next_seq.saturating_add(1);
                    })
                });
            }
            TelemetrySignalSink::Durable(file_log) => {
                if let Err(err) = file_log.append_next(self.producer, event) {
                    self.last_persist_error = Some(err);
                }
            }
        }
    }
}

pub(crate) fn persist_soft_limit_crossings(
    path: &Path,
    commit_oid: GitOid,
    crossings: &[SoftLimitCrossing],
) -> Result<(), BablSignalLogError> {
    if crossings.is_empty() {
        return Ok(());
    }
    let store = FileSignalLogStore::open(path)?;
    let mut observer = EventLogSoftLimitObserver::from_store(Box::new(store), commit_oid);
    for &crossing in crossings {
        observer.observe_soft_limit(crossing);
    }
    Ok(())
}

/// Observe execution soft-limit crossings through [`EventLogSoftLimitObserver`],
/// emitting human-readable warnings to `warning_sink` and persisting any observed
/// crossings into `<state_dir>/babl_signals.jsonl` when `state_dir` is `Some`.
pub(crate) fn observe_execution_soft_limits_with_log(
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
            drop(persist_soft_limit_crossings(
                &dir.join(BABL_SIGNAL_LOG_FILE_NAME),
                commit_oid,
                &crossings,
            ));
        }
    });
}

/// Observe stored per-job refusal soft-limit crossings through [`EventLogSoftLimitObserver`],
/// emitting human-readable warnings to `warning_sink` and persisting any observed
/// crossing into `<state_dir>/babl_signals.jsonl` when `state_dir` is `Some`.
pub(crate) fn observe_refusal_soft_limit_with_log(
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
            drop(persist_soft_limit_crossings(
                &dir.join(BABL_SIGNAL_LOG_FILE_NAME),
                commit_oid,
                &crossings,
            ));
        }
    });
}

#[cfg(test)]
#[path = "../tests/unit/telemetry.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/telemetry.rs"]
mod proptests;
