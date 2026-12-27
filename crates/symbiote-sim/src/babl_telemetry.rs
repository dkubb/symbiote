//! Deterministic simulation coverage for [`SignalLogStore`], [`SimSignalLogStore`],
//! [`EventLogSoftLimitObserver`], and `symbiote-babl` `Observed` operational
//! telemetry recording under seeded fault injection.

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
#[cfg(feature = "adapters")]
use symbiote_babl_runner::{
    BablFDecideOptions, BablFRecordMode, JobTelemetrySample, OutputFormat, RunPlanTelemetryEmitter,
    SignalLogPath, TelemetryBudget, WatchRepoPath, execute_babl_f_decide_with_store,
    execute_babl_f_propose_with_store, execute_babl_f_report_with_store,
    record_review_signals_to_store,
};
use symbiote_context::{Context, ContextStore, EXPECTED_MAX_CONTEXT_TOTAL_BYTES};
use symbiote_event_log::{Accepted, EventId, Refusal};
use symbiote_kernel::{CapabilityId, Fact, SessionId};
use symbiote_petri::GuardTag;
#[cfg(feature = "file-store")]
use symbiote_runtime::{BABL_SIGNAL_LOG_FILE_NAME, FileSignalLogStore};
use symbiote_runtime::{
    BablSignalLogError, Coordinator, DeterministicEnv, EventLogSoftLimitObserver,
    InMemoryEventLogStore, InMemorySignalLogStore, LogTailHealth, RUN_PLAN_TELEMETRY_PRODUCER_ID,
    SignalLogStore, SoftLimitObserver as _, TickOutcome, allocate_next_signal_id,
    build_signal_subgraph, resolve_commit_oid,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::{FaultProfile, Percent};
use crate::rng::{SimRng, SimSeed};
use crate::store::all_true;
use crate::worker::{CapabilityBehavior, SimWorker};

#[cfg(feature = "file-store")]
static SIM_BABL_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Seeded fault-injection configuration for [`SimSignalLogStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimSignalLogFaultConfig {
    /// Probability (`0..=100`) that an append fails with a transient write I/O error.
    pub write_fail_pct: Percent,
    /// Conditional probability (`0..=100`) that a failed write also fails rollback and poisons the store.
    pub rollback_fail_pct: Percent,
}

impl SimSignalLogFaultConfig {
    /// Clean fault-free configuration.
    #[must_use]
    pub const fn clean() -> Self {
        Self { write_fail_pct: Percent::ZERO, rollback_fail_pct: Percent::ZERO }
    }
}

/// Deterministic simulator implementation of [`SignalLogStore`] with seeded
/// write-failure, rollback-poisoning, concurrent-lock refusal, and torn-tail
/// crash-recovery injection.
#[derive(Debug, Clone)]
pub struct SimSignalLogStore {
    inner: InMemorySignalLogStore,
    rng: SimRng,
    faults: SimSignalLogFaultConfig,
    lock_held: bool,
    tail_health: LogTailHealth,
    poisoned: bool,
    write_failures_injected: usize,
    lock_refusals_injected: usize,
    torn_tails_recovered: usize,
}

impl SimSignalLogStore {
    /// Construct a clean [`SimSignalLogStore`] with zero injected faults.
    #[must_use]
    pub fn new(seed: SimSeed) -> Self {
        Self::with_faults(seed, SimSignalLogFaultConfig::clean())
    }

    /// Construct a [`SimSignalLogStore`] driven by `seed` and `faults`.
    #[must_use]
    pub fn with_faults(seed: SimSeed, faults: SimSignalLogFaultConfig) -> Self {
        Self {
            inner: InMemorySignalLogStore::new(),
            rng: SimRng::new(seed),
            faults,
            lock_held: false,
            tail_health: LogTailHealth::Clean,
            poisoned: false,
            write_failures_injected: 0,
            lock_refusals_injected: 0,
            torn_tails_recovered: 0,
        }
    }

    /// Update the active seeded fault configuration.
    pub const fn set_faults(&mut self, faults: SimSignalLogFaultConfig) {
        self.faults = faults;
    }

    /// Set whether an external concurrent writer currently holds the exclusive lock.
    pub const fn set_lock_held(&mut self, held: bool) {
        self.lock_held = held;
    }

    /// Simulate reopening after a crash left an uncommitted partial trailing line,
    /// preserving all committed signals while recording [`LogTailHealth::TornTrailingLine`].
    pub const fn simulate_torn_tail_reopen(&mut self) {
        self.tail_health = LogTailHealth::TornTrailingLine;
        self.torn_tails_recovered = self.torn_tails_recovered.saturating_add(1);
    }

    /// Return `true` when rollback failure poisoned this store against further appends.
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Return total simulated transient write failures injected so far.
    #[must_use]
    pub const fn write_failures_injected(&self) -> usize {
        self.write_failures_injected
    }

    /// Return total simulated concurrent-writer lock refusals injected so far.
    #[must_use]
    pub const fn lock_refusals_injected(&self) -> usize {
        self.lock_refusals_injected
    }

    /// Return total simulated torn-tail recoveries observed so far.
    #[must_use]
    pub const fn torn_tails_recovered(&self) -> usize {
        self.torn_tails_recovered
    }
}

impl SignalLogStore for SimSignalLogStore {
    fn signal_log(&self) -> &SignalLog {
        self.inner.signal_log()
    }

    fn next_seq_for(&self, producer: u16) -> u64 {
        self.inner.next_seq_for(producer)
    }

    fn last_event_for(&self, producer: u16) -> Option<EventId> {
        self.inner.last_event_for(producer)
    }

    fn tail_health(&self) -> LogTailHealth {
        self.tail_health
    }

    fn append_event(
        &mut self,
        id: EventId,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        if self.poisoned {
            return Err(BablSignalLogError::Poisoned);
        }
        if self.lock_held {
            self.lock_refusals_injected = self.lock_refusals_injected.saturating_add(1);
            return Err(BablSignalLogError::LockHeld);
        }
        if self.rng.chance_percent(self.faults.write_fail_pct.as_u8()) {
            self.write_failures_injected = self.write_failures_injected.saturating_add(1);
            if self.rng.chance_percent(self.faults.rollback_fail_pct.as_u8()) {
                self.poisoned = true;
                return Err(BablSignalLogError::Poisoned);
            }
            return Err(BablSignalLogError::Io {
                op: "write",
                detail: "simulated signal log write failure".to_owned(),
            });
        }
        self.inner.append_event(id, event)
    }

    fn append_next(
        &mut self,
        producer: u16,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        allocate_next_signal_id(self.signal_log().len(), self.next_seq_for(producer), producer)
            .and_then(|id| self.append_event(id, event))
    }
}

/// Deterministic simulation summary returned by [`run_babl_signal_store_fault_scenario`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BablSignalStoreFaultReport {
    /// Deterministic seed driving the simulation.
    pub seed: SimSeed,
    /// Number of transient write failures injected and cleanly recovered via retry.
    pub write_failures_recovered: usize,
    /// Number of concurrent-writer lock refusals enforced fail-closed.
    pub lock_refusals_enforced: usize,
    /// Whether torn-tail recovery preserved committed signals and sequence continuity.
    pub torn_tail_recovered: bool,
    /// Whether rollback failure poisoned the store and blocked subsequent appends.
    pub rollback_poison_enforced: bool,
    /// Whether on-disk `FileSignalLogStore` parity (lock contention + torn-tail truncation) passed.
    pub file_store_parity_passed: bool,
}

/// Deterministic simulation summary returned by [`run_babl_runner_orchestration_scenario`].
#[cfg(feature = "adapters")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BablRunnerSimReport {
    /// Deterministic seed driving the simulation.
    pub seed: SimSeed,
    /// Number of operational telemetry signals emitted by `RunPlanTelemetryEmitter` into `SimSignalLogStore`.
    pub telemetry_events_emitted: usize,
    /// Number of cross-review signals recorded through `record_review_signals_to_store`.
    pub review_signals_recorded: usize,
    /// Number of `babl-f` promotion proposals recorded into `SimSignalLogStore`.
    pub proposals_recorded: usize,
    /// Whether `execute_babl_f_propose_with_store` failed closed on injected write faults without mutating the log.
    pub write_fault_refused_cleanly: bool,
    /// Whether `execute_babl_f_decide_with_store` transitioned the recorded proposal to `Accepted`.
    pub ruling_accepted: bool,
}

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

#[cfg(feature = "file-store")]
fn verify_file_signal_store_fault_parity(oid: &GitOid) -> bool {
    let n = SIM_BABL_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("symbiote-sim-signal-store-{}-{n}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
    let passed = FileSignalLogStore::open(&log_path)
        .ok()
        .zip(build_sim_telemetry_event(oid.clone(), "committed event 1", None))
        .and_then(|(mut writer, ev1)| {
            let lock_refused =
                FileSignalLogStore::open(&log_path).err() == Some(BablSignalLogError::LockHeld);
            let acc1 = writer.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev1).ok();
            drop(writer);
            acc1.map(|a1| (lock_refused, a1.id()))
        })
        .and_then(|(lock_refused, first_id)| {
            fs::read(&log_path)
                .ok()
                .and_then(|mut raw| {
                    raw.extend_from_slice(b"{\"format_version\":1,\"torn");
                    fs::write(&log_path, &raw).ok()
                })
                .and_then(|()| FileSignalLogStore::load_readonly_with_health(&log_path).ok())
                .map(|(ro_log, ro_health)| {
                    let ro_ok = all_true(&[
                        ro_log.len() == 1,
                        ro_health == LogTailHealth::TornTrailingLine,
                    ]);
                    (lock_refused, ro_ok, first_id)
                })
        })
        .and_then(|(lock_refused, ro_ok, first_id)| {
            FileSignalLogStore::open(&log_path)
                .ok()
                .zip(build_sim_telemetry_event(oid.clone(), "committed event 2", Some(first_id)))
                .and_then(|(mut reopened, ev2)| {
                    let reopen_torn = reopened.tail_health() == LogTailHealth::TornTrailingLine;
                    let seq_ok = reopened.next_seq_for(RUN_PLAN_TELEMETRY_PRODUCER_ID) == 2;
                    let acc2 = reopened.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev2).ok();
                    drop(reopened);
                    acc2.map(|a2| {
                        all_true(&[
                            lock_refused,
                            ro_ok,
                            reopen_torn,
                            seq_ok,
                            a2.depth().as_u16() == 1,
                        ])
                    })
                })
        })
        .and_then(|mid_ok| {
            FileSignalLogStore::load_readonly_with_health(&log_path).ok().map(
                |(final_log, final_health)| {
                    all_true(&[mid_ok, final_log.len() == 2, final_health == LogTailHealth::Clean])
                },
            )
        })
        .unwrap_or(false);
    drop(fs::remove_dir_all(&dir));
    passed
}

/// Execute a deterministic simulation verifying [`SignalLogStore`] torn-tail
/// recovery, transient write-failure rollback, rollback-failure poisoning,
/// single-writer lock contention refusal, and on-disk [`FileSignalLogStore`] parity.
#[must_use]
pub fn run_babl_signal_store_fault_scenario(seed: u64) -> BablSignalStoreFaultReport {
    let sim_seed = SimSeed(seed);
    let commit_hex = format!("{seed:040x}");
    let mut report = BablSignalStoreFaultReport {
        seed: sim_seed,
        write_failures_recovered: 0,
        lock_refusals_enforced: 0,
        torn_tail_recovered: false,
        rollback_poison_enforced: false,
        file_store_parity_passed: false,
    };
    let _ = resolve_commit_oid(Some(&commit_hex)).map(|oid| {
        report = run_signal_store_faults_with_oid(sim_seed, &oid);
    });
    report
}

fn run_signal_store_faults_with_oid(sim_seed: SimSeed, oid: &GitOid) -> BablSignalStoreFaultReport {
    let mut store = SimSignalLogStore::new(sim_seed);
    let mut torn_tail_recovered = false;
    let mut rollback_poison_enforced = false;

    let _ = build_sim_telemetry_event(oid.clone(), "signal 1", None)
        .and_then(|ev1| store.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev1).ok())
        .and_then(|acc1| {
            // 1. Concurrent lock contention fails closed without mutating state.
            store.set_lock_held(true);
            build_sim_telemetry_event(oid.clone(), "blocked by lock", Some(acc1.id()))
                .map(|ev_locked| (acc1.id(), ev_locked))
        })
        .map(|(acc1_id, ev_locked)| {
            let refused = matches!(
                store.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev_locked),
                Err(BablSignalLogError::LockHeld)
            );
            let unchanged = all_true(&[
                store.signal_log().len() == 1,
                store.next_seq_for(RUN_PLAN_TELEMETRY_PRODUCER_ID) == 2,
            ]);
            store.set_lock_held(false);

            // 2. Torn-tail reopen preserves committed signal and sequence continuity.
            store.simulate_torn_tail_reopen();
            let torn_ok = all_true(&[
                refused,
                unchanged,
                store.tail_health() == LogTailHealth::TornTrailingLine,
                store.torn_tails_recovered() == 1,
                store.signal_log().len() == 1,
            ]);

            // 3. Transient write failure leaves committed state intact so retry succeeds.
            store.set_faults(SimSignalLogFaultConfig {
                write_fail_pct: Percent::HUNDRED,
                rollback_fail_pct: Percent::ZERO,
            });
            let _ = build_sim_telemetry_event(oid.clone(), "signal 2", Some(acc1_id)).map(|ev2| {
                let transient_err = matches!(
                    store.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev2.clone()),
                    Err(BablSignalLogError::Io { op: "write", .. })
                );
                let clean_after_fail = all_true(&[
                    store.signal_log().len() == 1,
                    store.next_seq_for(RUN_PLAN_TELEMETRY_PRODUCER_ID) == 2,
                    !store.is_poisoned(),
                ]);
                store.set_faults(SimSignalLogFaultConfig::clean());
                let retried_ok = store
                    .append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev2)
                    .is_ok_and(|acc2| acc2.depth().as_u16() == 1);
                torn_tail_recovered =
                    all_true(&[torn_ok, transient_err, clean_after_fail, retried_ok]);
            });

            // 4. Rollback failure poisons store so subsequent appends fail closed.
            store.set_faults(SimSignalLogFaultConfig {
                write_fail_pct: Percent::HUNDRED,
                rollback_fail_pct: Percent::HUNDRED,
            });
            let last = store.last_event_for(RUN_PLAN_TELEMETRY_PRODUCER_ID);
            let _ = build_sim_telemetry_event(oid.clone(), "signal 3", last).map(|ev3| {
                let first_poison = matches!(
                    store.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev3.clone()),
                    Err(BablSignalLogError::Poisoned)
                );
                store.set_faults(SimSignalLogFaultConfig::clean());
                let second_poison = matches!(
                    store.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev3),
                    Err(BablSignalLogError::Poisoned)
                );
                rollback_poison_enforced = all_true(&[
                    first_poison,
                    second_poison,
                    store.is_poisoned(),
                    store.signal_log().len() == 2,
                ]);
            });
        });

    let mut file_store_parity_passed = true;
    #[cfg(feature = "file-store")]
    {
        file_store_parity_passed &= verify_file_signal_store_fault_parity(oid);
    }

    BablSignalStoreFaultReport {
        seed: sim_seed,
        write_failures_recovered: store.write_failures_injected(),
        lock_refusals_enforced: store.lock_refusals_injected(),
        torn_tail_recovered,
        rollback_poison_enforced,
        file_store_parity_passed,
    }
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
                        rule_transitions: None,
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
    let matched = FileSignalLogStore::open(&log_path)
        .ok()
        .and_then(|file_store| {
            let mut durable_obs =
                EventLogSoftLimitObserver::from_store(Box::new(file_store), oid.clone());
            for &c in crossings {
                durable_obs.observe_soft_limit(c);
            }
            let ok_no_err = durable_obs.last_persist_error().is_none();
            drop(durable_obs);
            FileSignalLogStore::load_readonly(&log_path)
                .ok()
                .map(|replayed| ok_no_err & (replayed.len() == expected_len))
        })
        .unwrap_or(false);
    drop(fs::remove_dir_all(&dir));
    matched
}

/// Execute a deterministic Tier 4 simulation directly invoking Tier 3
/// `symbiote-babl-runner` orchestration workflows (`RunPlanTelemetryEmitter`,
/// `record_review_signals_to_store`, `execute_babl_f_report_with_store`,
/// `execute_babl_f_propose_with_store`, and `execute_babl_f_decide_with_store`)
/// against [`SimSignalLogStore`] with seeded write-fault injection and zero
/// filesystem I/O.
#[cfg(feature = "adapters")]
#[must_use]
pub fn run_babl_runner_orchestration_scenario(seed: u64) -> BablRunnerSimReport {
    let sim_seed = SimSeed(seed);
    let commit_hex = format!("{seed:040x}");
    let mut report = BablRunnerSimReport {
        seed: sim_seed,
        telemetry_events_emitted: 0,
        review_signals_recorded: 0,
        proposals_recorded: 0,
        write_fault_refused_cleanly: false,
        ruling_accepted: false,
    };
    let _ = resolve_commit_oid(Some(&commit_hex)).map(|oid| {
        report = run_babl_runner_orchestration_with_oid(sim_seed, &oid);
    });
    report
}

#[cfg(feature = "adapters")]
fn run_babl_runner_orchestration_with_oid(sim_seed: SimSeed, oid: &GitOid) -> BablRunnerSimReport {
    // 1. RunPlanTelemetryEmitter over SimSignalLogStore detects budget overrun in-memory.
    let mut emitter = RunPlanTelemetryEmitter::from_store(
        Box::new(SimSignalLogStore::new(sim_seed)),
        oid.clone(),
        TelemetryBudget::default(),
    );
    emitter.observe_job_telemetry(JobTelemetrySample {
        job_id: symbiote_kernel::JobId::const_new::<1>(),
        elapsed_ms: 90_000,
        total_tokens: 500_000,
        cost_micros: 20_000_000,
    });
    let telemetry_events_emitted = emitter.signal_log().len();

    // 2. Cross-review signal recording + babl-f report/propose/decide over SimSignalLogStore.
    let mut store = SimSignalLogStore::new(sim_seed);
    let mut review_signals_recorded = 0usize;
    let mut proposals_recorded = 0usize;
    let mut write_fault_refused_cleanly = false;
    let mut ruling_accepted = false;

    let _ = build_sim_telemetry_event(oid.clone(), "sim cross-review observation 1", None)
        .zip(build_sim_telemetry_event(oid.clone(), "sim cross-review observation 2", None))
        .zip(SignalLogPath::try_new("sim://babl-signals.jsonl".to_owned()).ok())
        .map(|((ev1, ev2), log_path)| {
            drop(record_review_signals_to_store(&mut store, &[ev1, ev2]).map(|ids| {
                review_signals_recorded = ids.len();
            }));
            let rep = execute_babl_f_report_with_store(&store, &[], log_path.clone());
            let before_fault_len = store.signal_log().len();

            // Inject 100% transient write fault: propose --record must fail closed cleanly.
            store.set_faults(SimSignalLogFaultConfig {
                write_fail_pct: Percent::HUNDRED,
                rollback_fail_pct: Percent::ZERO,
            });
            let fault_err = execute_babl_f_propose_with_store(
                &mut store,
                &[],
                log_path.clone(),
                Some(oid),
                BablFRecordMode::AppendToLog,
            )
            .is_err();
            write_fault_refused_cleanly = all_true(&[
                fault_err,
                store.signal_log().len() == before_fault_len,
                rep.report.total_events == review_signals_recorded,
            ]);

            // Clear faults: propose --record persists proposals, then decide accepts the first.
            store.set_faults(SimSignalLogFaultConfig::clean());
            drop(
                execute_babl_f_propose_with_store(
                    &mut store,
                    &[],
                    log_path.clone(),
                    Some(oid),
                    BablFRecordMode::AppendToLog,
                )
                .map(|prop_out| {
                    proposals_recorded = prop_out.recorded_event_ids.len();
                    let _ = prop_out
                        .recorded_event_ids
                        .first()
                        .copied()
                        .zip(RationaleText::try_new("Accepted in Tier 4 DST".to_owned()).ok())
                        .zip(WatchRepoPath::try_new(".".to_owned()).ok())
                        .map(|((target_event, rationale), repo_path)| {
                            let decide_opts = BablFDecideOptions {
                                repo_path,
                                signal_log: Some(log_path.clone()),
                                target_event,
                                verdict: HumanVerdict::Accepted,
                                rationale,
                                preferences: None,
                                commit_oid: Some(oid.clone()),
                                supersedes_rule: None,
                                trade_off: None,
                                retirement_gate: None,
                                format: OutputFormat::Json,
                            };
                            drop(
                                execute_babl_f_decide_with_store(
                                    &mut store,
                                    &[],
                                    &decide_opts,
                                    log_path,
                                )
                                .map(|dec_out| {
                                    ruling_accepted =
                                        dec_out.resulting_status == ClaimStatus::Accepted;
                                }),
                            );
                        });
                }),
            );
        });

    BablRunnerSimReport {
        seed: sim_seed,
        telemetry_events_emitted,
        review_signals_recorded,
        proposals_recorded,
        write_fault_refused_cleanly,
        ruling_accepted,
    }
}

/// Execute a deterministic simulation verifying [`EventLogSoftLimitObserver`]
/// `1x` soft-limit recording through [`SimSignalLogStore`], `InDoubt`/retry
/// operational telemetry recording, subgraph binding, durable JSONL replay
/// parity, and fail-closed refusal of automated acceptance or direct
/// `Observed -> Accepted` transitions.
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

fn append_sim_observation(oid: &GitOid, msg: &str, store: &mut SimSignalLogStore) {
    let last_parent = store.last_event_for(RUN_PLAN_TELEMETRY_PRODUCER_ID);
    drop(
        build_sim_telemetry_event(oid.clone(), msg, last_parent)
            .map(|ev| store.append_next(RUN_PLAN_TELEMETRY_PRODUCER_ID, ev)),
    );
}

fn record_sim_fact(oid: &GitOid, fact: &Fact, store: &mut SimSignalLogStore) {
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
        append_sim_observation(oid, &msg, store);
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
    store: &mut SimSignalLogStore,
) -> bool {
    match coord.tick() {
        Ok(TickOutcome::Progressed(accepted)) => {
            record_sim_fact(oid, accepted.payload(), store);
            if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload() {
                let job_id = *job;
                let _ = coord.retry_job(job_id, accepted.id()).ok().map(|retried| {
                    coord.worker_mut().notify_job_retried(job_id);
                    record_sim_fact(oid, retried.payload(), store);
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

    let mut telemetry_store = SimSignalLogStore::new(sim_seed);
    let mut soft_observer = EventLogSoftLimitObserver::from_store(
        Box::new(SimSignalLogStore::new(sim_seed)),
        oid.clone(),
    );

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
                if step_babl_sim_tick(&mut coord, oid, &mut telemetry_store) {
                    break;
                }
            }
            coord.observe_soft_limits(&mut soft_observer);
        });

    let soft_limit_events = soft_observer.signal_log().len();
    let operational_events = telemetry_store.signal_log().len();
    let auto_accept_refusals = count_unauthorized_auto_accept_refusals(oid);
    let mut log_copy = telemetry_store.signal_log().clone();
    let direct_transition_refused =
        verify_direct_observed_to_accepted_refused(&mut log_copy, oid.clone());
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
