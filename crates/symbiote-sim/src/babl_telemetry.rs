//! Deterministic simulation coverage for [`EventLogSoftLimitObserver`] and
//! `symbiote-babl` `Observed` operational telemetry recording.

#[cfg(feature = "file-store")]
use std::fs;
#[cfg(feature = "file-store")]
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, FormatVersion as BablFormatVersion, GitOid,
    HumanRulingPayload, HumanVerdict, LinkedTags, ObservationPayload, PreventionLayer,
    RationaleText, SignalAdmissionError, SignalBody, SignalEvent, SignalEventError,
    SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_context::{Context, ContextStore, EXPECTED_MAX_CONTEXT_TOTAL_BYTES};
use symbiote_event_log::{EventId, Refusal};
use symbiote_kernel::{CapabilityId, Fact, SessionId};
use symbiote_petri::GuardTag;
#[cfg(feature = "file-store")]
use symbiote_runtime::{BABL_SIGNAL_LOG_FILE_NAME, FileSignalLog};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogSoftLimitObserver, InMemoryEventLogStore,
    RUN_PLAN_TELEMETRY_PRODUCER_ID, SoftLimitObserver as _, TickOutcome, build_signal_subgraph,
    resolve_commit_oid,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::{FaultProfile, Percent};
use crate::rng::SimSeed;
use crate::worker::{CapabilityBehavior, SimWorker};

#[cfg(feature = "file-store")]
static SIM_BABL_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Deterministic simulation summary returned by [`run_babl_telemetry_observation_scenario`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BablTelemetrySimReport {
    /// Deterministic seed driving the simulation.
    pub seed: SimSeed,
    /// Number of `SignalSource::SoftLimit` `ClaimStatus::Observed` events recorded.
    pub soft_limit_events: usize,
    /// Number of `SignalSource::RunPlanTelemetry` `ClaimStatus::Observed` events recorded.
    pub operational_events: usize,
    /// Number of unauthorized automated `ClaimStatus::Accepted` attempts rejected fail-closed.
    pub auto_accept_refusals: usize,
    /// Whether a direct `Observed -> Accepted` ruling was refused by `SignalLog::admit`.
    pub direct_transition_refused: bool,
    /// Whether durable JSONL replay matched the in-memory `SignalLog` (`true` when `file-store` enabled).
    pub durable_replay_matched: bool,
}

fn build_sim_telemetry_event(
    oid: GitOid,
    summary_text: &str,
    parent: Option<EventId>,
) -> Option<SignalEvent> {
    let (affected_crates, linked_tags) = build_signal_subgraph(
        &["symbiote-kernel", "symbiote-runtime", "symbiote-sim"],
        &["@BABL-10", "@BABL-12", "@SIM-03"],
    );
    let causal_parents = CausalParents::try_new(parent.into_iter().collect()).unwrap_or_default();
    SignalSummary::try_new(summary_text.to_owned()).ok().and_then(|summary| {
        SignalEvent::try_new(SignalEventParams {
            format_version: BablFormatVersion::V1,
            source: SignalSource::RunPlanTelemetry,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid: oid,
            affected_crates,
            linked_tags,
            causal_parents,
            body: SignalBody::Observation(ObservationPayload {
                summary,
                target_layer: Some(PreventionLayer::Evaluation),
                witness: None,
            }),
        })
        .ok()
    })
}

fn count_unauthorized_auto_accept_refusals(oid: &GitOid) -> usize {
    let mut refused = 0usize;
    let _ = SignalSummary::try_new("auto-accept attempt".to_owned()).ok().map(|summary| {
        let body = SignalBody::Observation(ObservationPayload {
            summary,
            target_layer: Some(PreventionLayer::BoundaryProof),
            witness: None,
        });
        for source in [SignalSource::SoftLimit, SignalSource::RunPlanTelemetry] {
            let res = SignalEvent::try_new(SignalEventParams {
                format_version: BablFormatVersion::V1,
                source,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Accepted,
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: body.clone(),
            });
            refused += usize::from(matches!(
                res,
                Err(SignalEventError::UnauthorizedSourceStatus {
                    status: ClaimStatus::Accepted,
                    ..
                })
            ));
        }
    });
    refused
}

fn verify_direct_observed_to_accepted_refused(log: &mut SignalLog, oid: GitOid) -> bool {
    let Some(target) = log.accepted().first().map(symbiote_event_log::Accepted::id) else {
        return false;
    };
    let mut refused = false;
    let _ = EventId::try_new(99, 1)
        .ok()
        .zip(RationaleText::try_new("direct accept must fail".to_owned()).ok())
        .and_then(|(ruling_id, rationale)| {
            CausalParents::try_new(vec![target]).ok().and_then(|parents| {
                SignalEvent::try_new(SignalEventParams {
                    format_version: BablFormatVersion::V1,
                    source: SignalSource::HumanRuling,
                    stratum: WorkStratum::L4,
                    status: ClaimStatus::Accepted,
                    commit_oid: oid,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: parents,
                    body: SignalBody::HumanRuling(HumanRulingPayload {
                        target_event: target,
                        verdict: HumanVerdict::Accepted,
                        rationale,
                        trade_off: None,
                    }),
                })
                .ok()
                .map(|event| {
                    refused = matches!(
                        log.admit(ruling_id, event),
                        Err(Refusal::DomainRejected(
                            SignalAdmissionError::InvalidLifecycleTransition {
                                from: ClaimStatus::Observed,
                                to: ClaimStatus::Accepted,
                                ..
                            }
                        ))
                    );
                })
            })
        });
    refused
}

#[cfg(feature = "file-store")]
fn verify_durable_soft_limit_replay(
    oid: &GitOid,
    crossings: &[symbiote_runtime::SoftLimitCrossing],
    expected_len: usize,
) -> bool {
    let n = SIM_BABL_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("symbiote-sim-babl-telemetry-{}-{n}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
    let matched = EventLogSoftLimitObserver::open(&log_path, oid.clone())
        .ok()
        .and_then(|mut durable_obs| {
            for &c in crossings {
                durable_obs.observe_soft_limit(c);
            }
            let ok_no_err = durable_obs.last_persist_error().is_none();
            drop(durable_obs);
            FileSignalLog::load_readonly(&log_path)
                .ok()
                .map(|replayed| ok_no_err & (replayed.len() == expected_len))
        })
        .unwrap_or(false);
    drop(fs::remove_dir_all(&dir));
    matched
}

/// Execute a deterministic simulation verifying [`EventLogSoftLimitObserver`]
/// `1x` soft-limit recording, `InDoubt`/retry operational telemetry recording,
/// subgraph binding, durable JSONL replay parity, and fail-closed refusal of
/// automated acceptance or direct `Observed -> Accepted` transitions.
#[must_use]
pub fn run_babl_telemetry_observation_scenario(seed: u64) -> BablTelemetrySimReport {
    let sim_seed = SimSeed(seed);
    let commit_hex = format!("{seed:040x}");
    let mut report = BablTelemetrySimReport {
        seed: sim_seed,
        soft_limit_events: 0,
        operational_events: 0,
        auto_accept_refusals: 0,
        direct_transition_refused: false,
        durable_replay_matched: false,
    };
    let _ = resolve_commit_oid(Some(&commit_hex)).map(|oid| {
        report = run_babl_telemetry_with_oid(sim_seed, &oid);
    });
    report
}

fn append_sim_observation(
    oid: &GitOid,
    msg: &str,
    telemetry_log: &mut SignalLog,
    next_seq: &mut u64,
    last_parent: &mut Option<EventId>,
) {
    let _ = build_sim_telemetry_event(oid.clone(), msg, *last_parent)
        .zip(EventId::try_new(RUN_PLAN_TELEMETRY_PRODUCER_ID, *next_seq).ok())
        .and_then(|(ev, id)| telemetry_log.admit(id, ev).ok())
        .map(|acc| {
            *last_parent = Some(acc.id());
            *next_seq = next_seq.saturating_add(1);
        });
}

fn record_sim_fact(
    oid: &GitOid,
    fact: &Fact,
    telemetry_log: &mut SignalLog,
    next_seq: &mut u64,
    last_parent: &mut Option<EventId>,
) {
    let summary = match fact {
        Fact::JobInDoubt { job, .. } => Some(format!("sim in_doubt on job {}", job.as_u64())),
        Fact::RetryEvidenceRecorded { job, .. } => {
            Some(format!("sim retry_evidence on job {}", job.as_u64()))
        }
        Fact::JobRetried { superseded, replacement, .. } => {
            Some(format!("sim retry {} -> {}", superseded.as_u64(), replacement.as_u64()))
        }
        Fact::SessionStarted { .. }
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRunning { .. }
        | Fact::CancelRequested { .. }
        | Fact::CancelAcknowledged { .. }
        | Fact::JobSucceeded { .. }
        | Fact::JobFailed { .. }
        | Fact::JobCancelled { .. }
        | Fact::LateNotificationRecorded { .. }
        | Fact::SpliceAdmitted { .. }
        | Fact::SpliceRejected { .. }
        | Fact::AdmissionsPaused { .. }
        | Fact::AdmissionsResumed { .. }
        | Fact::SteeringGuidanceQueued { .. }
        | Fact::SessionCompleted { .. }
        | Fact::SessionCancelled { .. }
        | Fact::ContextUpdated { .. } => None,
    };
    let _ = summary.map(|msg| {
        append_sim_observation(oid, &msg, telemetry_log, next_seq, last_parent);
    });
}

fn step_babl_sim_tick(
    coord: &mut Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        SimWorker,
        DeterministicEnv,
        CausalFifoRanker,
    >,
    oid: &GitOid,
    telemetry_log: &mut SignalLog,
    next_seq: &mut u64,
    last_parent: &mut Option<EventId>,
) -> bool {
    match coord.tick() {
        Ok(TickOutcome::Progressed(accepted)) => {
            record_sim_fact(oid, accepted.payload(), telemetry_log, next_seq, last_parent);
            if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload() {
                let job_id = *job;
                let _ = coord.retry_job(job_id, accepted.id()).ok().map(|retried| {
                    coord.worker_mut().notify_job_retried(job_id);
                    record_sim_fact(oid, retried.payload(), telemetry_log, next_seq, last_parent);
                });
            }
            false
        }
        Ok(TickOutcome::Completed(_)) => true,
        Ok(TickOutcome::Blocked(_)) => {
            let _ = coord.worker_mut().step_delivery();
            false
        }
        Ok(
            TickOutcome::ReportRefused { .. }
            | TickOutcome::ReportDropped { .. }
            | TickOutcome::Stuck(_)
            | TickOutcome::Idle,
        )
        | Err(_) => false,
    }
}

fn run_babl_telemetry_with_oid(sim_seed: SimSeed, oid: &GitOid) -> BablTelemetrySimReport {
    let cap1 = CapabilityId::const_new::<1>();
    let cap2 = CapabilityId::const_new::<2>();
    let profile = FaultProfile { in_doubt_pct: Percent::HUNDRED, ..FaultProfile::clean() };
    let mut worker = SimWorker::new(sim_seed, profile);
    worker.register_capability(cap1, CapabilityBehavior::ok("s1"));
    worker.register_capability(cap2, CapabilityBehavior::ok("s2"));

    let mut telemetry_log = SignalLog::with_defaults();
    let mut next_seq: u64 = 1;
    let mut last_parent: Option<EventId> = None;
    let mut soft_observer = EventLogSoftLimitObserver::in_memory(oid.clone());

    let _ = sequence(vec![cap1, cap2])
        .ok()
        .zip(Context::try_new(vec!["x".repeat(EXPECTED_MAX_CONTEXT_TOTAL_BYTES + 1)]).ok())
        .map(|(wf, big_ctx)| {
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(coord.start_session(
                SessionId::const_new::<1>(),
                wf,
                big_ctx,
                GuardTag::const_new::<1>(),
            ));
            for _ in 0..128 {
                if step_babl_sim_tick(
                    &mut coord,
                    oid,
                    &mut telemetry_log,
                    &mut next_seq,
                    &mut last_parent,
                ) {
                    break;
                }
            }
            coord.observe_soft_limits(&mut soft_observer);
        });

    let soft_limit_events = soft_observer.signal_log().len();
    let operational_events = telemetry_log.len();
    let auto_accept_refusals = count_unauthorized_auto_accept_refusals(oid);
    let direct_transition_refused =
        verify_direct_observed_to_accepted_refused(&mut telemetry_log, oid.clone());
    let mut durable_replay_matched = true;
    #[cfg(feature = "file-store")]
    {
        durable_replay_matched &=
            verify_durable_soft_limit_replay(oid, &soft_observer.crossings(), soft_limit_events);
    }

    BablTelemetrySimReport {
        seed: sim_seed,
        soft_limit_events,
        operational_events,
        auto_accept_refusals,
        direct_transition_refused,
        durable_replay_matched,
    }
}

#[cfg(test)]
#[path = "../tests/unit/babl_telemetry.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/babl_telemetry.rs"]
mod proptests;
