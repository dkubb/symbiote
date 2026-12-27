//! Durable on-disk `SessionPersistence` (`FileEventLogStore`, `FileContextLog`,
//! and `contexts.json` snapshot) chaos scenario: mid-flight drop/reopen cycles,
//! exact parity against `InMemoryEventLogStore`, `replay_with_contexts`
//! confluence, and fail-closed corruption probing.

use core::ops::ControlFlow;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_kernel::{CapabilityId, ExecutionState, Fact, SessionId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    ArtifactDigest, ArtifactLookup, ArtifactStatus, ArtifactStore as _, ArtifactStoreError,
    ContextStoreSink, Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore,
    FileArtifactStore, FileContextLog, FileEventLogStore, InMemoryArtifactStore,
    InMemoryEventLogStore, LogTailHealth, ProducerDescriptor, RuntimeError, SessionPersistence,
    TickKind, TickOutcome, load_context_store,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::{
    OracleError, check_last_submission_ranked_prefix, check_no_stranded_jobs,
    check_worker_ownership_on_completion, verify_producer_provenance,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::{DemoScenario, EXPECTED_DEMO_CONTEXT, SimError};
use crate::store::{
    SimTickStep, all_true, classify_sim_tick_outcome, drive_ticks_until_done_dyn, ensure_oracle,
    ensure_snapshot_parity, finish_oracle, load_snapshot_for_sim, notify_retried_worker,
    record_check, store_err_to_sim, verify_coord_step_with_contexts_and_parity,
};
use crate::worker::SimWorker;

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

const MAX_FS_TICKS: usize = 1024;
const MAX_FS_REOPENS: usize = 6;
const MAX_TEMP_DIR_ATTEMPTS: usize = 64;

struct TempSessionDir {
    path: PathBuf,
}

impl TempSessionDir {
    fn create_in(
        base: &Path,
        label: &str,
        seed: u64,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> Result<Self, SimError> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-sim-{label}-{pid}-{seed}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(SimError::Runtime(RuntimeError::Store(
                        symbiote_runtime::StoreError::Io {
                            op: symbiote_runtime::StoreIoOp::CreateDirectory,
                            kind: symbiote_runtime::StoreIoErrorKind::from_io_error_kind(
                                err.kind(),
                            ),
                        },
                    )));
                }
            }
        }
        Err(SimError::Runtime(RuntimeError::Store(symbiote_runtime::StoreError::Io {
            op: symbiote_runtime::StoreIoOp::CreateDirectory,
            kind: symbiote_runtime::StoreIoErrorKind::AlreadyExists,
        })))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSessionDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

/// Verification summary returned by [`run_file_store_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStoreChaosReport {
    /// Seed controlling fault injection, reopen timing, and confluence checks.
    pub seed: SimSeed,
    /// Total `Coordinator::tick` calls executed against durable on-disk stores.
    pub ticks: usize,
    /// Number of mid-flight crash/reopen cycles recovered from disk via `SessionPersistence`.
    pub disk_reopens: usize,
    /// Dynamic `SpliceAdmitted` facts committed to `event_log.jsonl`.
    pub splices_admitted: usize,
    /// Protocol-hostile or stale reports persisted as rejected lines in `event_log.jsonl`.
    pub reports_refused: usize,
    /// Whether the disk-backed run matched an `InMemoryEventLogStore` twin identically.
    pub in_memory_parity_verified: bool,
    /// Whether `SessionPersistence::save_contexts` / `load_contexts` round-tripped identically.
    pub contexts_snapshot_round_trip_verified: bool,
    /// Count of distinct on-disk corruption, lock-contention, and bijection probes rejected fail-closed.
    pub corruption_probes_rejected: usize,
    /// Randomized causal linearizations verified via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
    /// Final `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
}

type DiskCoordinator = Coordinator<
    String,
    FileEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    CausalFifoRanker,
    FileContextLog,
    FileArtifactStore,
>;

fn recover_from_disk(
    persistence: &SessionPersistence,
    worker: SimWorker,
    capacity: Capacity,
) -> Result<DiskCoordinator, SimError> {
    persistence.open_event_log().map_err(store_err_to_sim).and_then(|event_store| {
        persistence.open_context_log::<String>().map_err(store_err_to_sim).and_then(
            |(context_log, contexts)| {
                persistence.open_artifact_store().map_err(store_err_to_sim).and_then(|artifacts| {
                    Coordinator::recover_with_context_sink(
                        event_store,
                        DemoScenario::build_catalog(),
                        worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(capacity, CausalFifoRanker),
                        contexts,
                        context_log,
                    )
                    .map_err(SimError::Runtime)
                    .and_then(|coord| {
                        let coord = coord.with_artifact_store(artifacts);
                        verify_coord_step_with_contexts_and_parity(&coord, capacity)
                            .map_err(SimError::Oracle)
                            .map(|()| coord)
                    })
                })
            },
        )
    })
}

struct DiskRunResult {
    ticks: usize,
    disk_reopens: usize,
    splices_admitted: usize,
    reports_refused: usize,
    snapshot: EventLogSnapshot,
    contexts: ContextStore<String>,
    final_context_items: Vec<String>,
}

fn verify_readonly_live_observability(
    persistence: &SessionPersistence,
    expected_accepted_len: usize,
) -> Result<(), SimError> {
    SessionPersistence::open_readonly(persistence.dir()).map_err(store_err_to_sim).and_then(|ro| {
        ro.load_readonly_event_log_snapshot().map_err(store_err_to_sim).and_then(|ro_snap| {
            ro.load_readonly_contexts::<String>().map_err(store_err_to_sim).and_then(|ro_ctx| {
                ensure_snapshot_parity(
                    ro_snap.accepted.len() == expected_accepted_len,
                    "readonly_live_observability",
                )
                .and_then(|()| {
                    ExecutionState::replay_with_contexts(&ro_snap.accepted, &ro_ctx)
                        .ok()
                        .ok_or(SimError::Oracle(OracleError::StoreSnapshotMismatch {
                            detail: "readonly_live_observability",
                        }))
                        .and_then(|replayed| {
                            let ro_artifacts = ro.open_readonly_artifact_store();
                            verify_producer_provenance(&replayed.view(), &ro_artifacts)
                                .map_err(SimError::Oracle)
                                .map(|_| ())
                        })
                })
            })
        })
    })
}

fn finalize_disk_run_result(
    coord: DiskCoordinator,
    exit_tokens: &[symbiote_kernel::KernelToken],
    ticks: usize,
    disk_reopens: usize,
    reports_refused: usize,
) -> Result<DiskRunResult, SimError> {
    check_no_stranded_jobs(coord.view())
        .map_err(SimError::Oracle)
        .and_then(|()| {
            check_worker_ownership_on_completion(coord.worker(), coord.view())
                .map_err(SimError::Oracle)
        })
        .and_then(|()| {
            verify_producer_provenance(&coord.view(), coord.artifacts())
                .map_err(SimError::Oracle)
                .and_then(|resolved_provenance| {
                    ensure_oracle(resolved_provenance > 0, "disk_producer_provenance_empty")
                })
        })
        .and_then(|()| {
            load_snapshot_for_sim(coord.store()).map(|snapshot| {
                let splices_admitted = snapshot
                    .accepted
                    .iter()
                    .filter(|ev| matches!(ev.payload(), Fact::SpliceAdmitted { .. }))
                    .count();
                let final_context_items = exit_tokens
                    .first()
                    .and_then(|tok| coord.contexts().get(*tok.data()))
                    .map_or_default(|c| c.items().to_vec());
                let final_contexts = coord.contexts().clone();
                drop(coord);
                DiskRunResult {
                    ticks,
                    disk_reopens,
                    splices_admitted,
                    reports_refused,
                    snapshot,
                    contexts: final_contexts,
                    final_context_items,
                }
            })
        })
}

enum DiskStepState {
    Continue(Box<DiskCoordinator>),
    Done(DiskRunResult),
}

fn disk_step_to_flow(
    step: Result<DiskStepState, SimError>,
) -> ControlFlow<Result<DiskRunResult, SimError>, DiskCoordinator> {
    match step {
        Ok(DiskStepState::Continue(next)) => ControlFlow::Continue(*next),
        Ok(DiskStepState::Done(done)) => ControlFlow::Break(Ok(done)),
        Err(err) => ControlFlow::Break(Err(err)),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-tick helper keeps file-store reopen loop concise and branch-clean"
)]
fn step_disk_backed_tick(
    mut coord: DiskCoordinator,
    persistence: &SessionPersistence,
    profile: FaultProfile,
    capacity: Capacity,
    rng: &mut SimRng,
    ticks: &mut usize,
    disk_reopens: &mut usize,
    reports_refused: &mut usize,
) -> Result<DiskStepState, SimError> {
    coord.tick().map_err(SimError::Runtime).and_then(|outcome| {
        *ticks += 1;
        verify_coord_step_with_contexts_and_parity(&coord, capacity)
            .map_err(SimError::Oracle)
            .and_then(|()| {
                if *ticks % 16 == 1 {
                    verify_readonly_live_observability(
                        persistence,
                        coord.view().event_log().accepted().len(),
                    )
                } else {
                    Ok(())
                }
            })
            .and_then(|()| classify_sim_tick_outcome(outcome, false, Some(reports_refused)))
            .and_then(|step| match step {
                SimTickStep::Completed(exit_tokens) => finalize_disk_run_result(
                    coord,
                    &exit_tokens,
                    *ticks,
                    *disk_reopens,
                    *reports_refused,
                )
                .map(DiskStepState::Done),
                SimTickStep::Continue | SimTickStep::Progressed(_) | SimTickStep::Blocked(_, _) => {
                    let action = match step {
                        SimTickStep::Progressed(accepted) => {
                            let prefix_ok =
                                if matches!(accepted.payload(), Fact::JobSubmitted { .. }) {
                                    check_last_submission_ranked_prefix(
                                        &coord.view(),
                                        coord.policy(),
                                    )
                                    .map_err(SimError::Oracle)
                                } else {
                                    Ok(())
                                };
                            prefix_ok.and_then(|()| {
                                handle_disk_progressed(
                                    &mut coord, &accepted, profile, capacity, rng,
                                )
                            })
                        }
                        SimTickStep::Blocked(_, _) => {
                            let _ = coord.worker_mut().step_delivery();
                            Ok(())
                        }
                        SimTickStep::Continue | SimTickStep::Completed(_) => Ok(()),
                    };
                    action.and_then(|()| {
                        if *disk_reopens < MAX_FS_REOPENS
                            && rng.chance_percent(profile.crash_recover_pct.as_u8())
                        {
                            let worker_state = coord.worker().clone();
                            // Drop releases OS locks on event_log.jsonl and contexts.jsonl before reopen.
                            drop(coord);
                            recover_from_disk(persistence, worker_state, capacity).map(|reopened| {
                                *disk_reopens += 1;
                                DiskStepState::Continue(Box::new(reopened))
                            })
                        } else {
                            Ok(DiskStepState::Continue(Box::new(coord)))
                        }
                    })
                }
            })
    })
}

fn run_disk_backed_demo(
    persistence: &SessionPersistence,
    seed: u64,
    profile: FaultProfile,
    max_ticks: usize,
) -> Result<DiskRunResult, SimError> {
    DemoScenario::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
        |workflow| {
            let capacity = Capacity::const_new::<4>();
            persistence.open_event_log().map_err(store_err_to_sim).and_then(|event_store| {
                persistence.open_context_log::<String>().map_err(store_err_to_sim).and_then(
                    |(context_log, contexts)| {
                        persistence.open_artifact_store().map_err(store_err_to_sim).and_then(
                            |artifacts| {
                                let worker = DemoScenario::build_worker(SimSeed(seed), profile)
                                    .with_variable_latency(true)
                                    .with_hostile_report_pct(Percent::const_new::<25>());

                                let mut coord = Coordinator::with_context_sink_and_artifact_store(
                                    event_store,
                                    DemoScenario::build_catalog(),
                                    worker,
                                    DeterministicEnv::new(),
                                    SchedulerPolicy::new(capacity, CausalFifoRanker),
                                    contexts,
                                    context_log,
                                    artifacts,
                                );
                                let init = sim_context!("goal");
                                coord
                                    .start_session(
                                        SessionId::const_new::<1>(),
                                        workflow,
                                        init,
                                        GuardTag::const_new::<1>(),
                                    )
                                    .map_err(SimError::Runtime)
                                    .and_then(|_| {
                                        verify_coord_step_with_contexts_and_parity(&coord, capacity)
                                            .map_err(SimError::Oracle)
                                    })
                                    .and_then(|()| {
                                        let mut rng =
                                            SimRng::from_u64(seed ^ 0x517c_c1b7_2722_0a95);
                                        let mut ticks = 0usize;
                                        let mut disk_reopens = 0usize;
                                        let mut reports_refused = 0usize;

                                        match (0..max_ticks).try_fold(coord, |active, _| {
                                            disk_step_to_flow(step_disk_backed_tick(
                                                active,
                                                persistence,
                                                profile,
                                                capacity,
                                                &mut rng,
                                                &mut ticks,
                                                &mut disk_reopens,
                                                &mut reports_refused,
                                            ))
                                        }) {
                                            ControlFlow::Break(res) => res,
                                            ControlFlow::Continue(_) => {
                                                Err(SimError::TickBudgetExceeded {
                                                    limit: max_ticks,
                                                })
                                            }
                                        }
                                    })
                            },
                        )
                    },
                )
            })
        },
    )
}

fn handle_disk_progressed(
    coord: &mut DiskCoordinator,
    accepted: &symbiote_event_log::Accepted<Fact>,
    profile: FaultProfile,
    capacity: Capacity,
    rng: &mut SimRng,
) -> Result<(), SimError> {
    match accepted.payload().clone() {
        Fact::JobRunning { job, .. } if rng.chance_percent(profile.cancel_race_pct.as_u8()) => {
            coord.request_cancel(job).map_err(SimError::Runtime).and_then(|_| {
                verify_coord_step_with_contexts_and_parity(coord, capacity)
                    .map_err(SimError::Oracle)
            })
        }
        Fact::RetryEvidenceRecorded { job, .. } => {
            coord.retry_job(job, accepted.id()).map_err(SimError::Runtime).and_then(|retried| {
                notify_retried_worker(coord.worker_mut(), retried.payload());
                verify_coord_step_with_contexts_and_parity(coord, capacity)
                    .map_err(SimError::Oracle)
            })
        }
        Fact::SessionStarted { .. }
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRunning { .. }
        | Fact::JobInDoubt { .. }
        | Fact::JobRetried { .. }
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
        | Fact::ContextUpdated { .. } => Ok(()),
    }
}

type TwinCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn handle_in_memory_twin_progressed(
    coord: &mut TwinCoordinator,
    accepted: &symbiote_event_log::Accepted<Fact>,
    profile: FaultProfile,
    rng: &mut SimRng,
) -> Result<(), SimError> {
    match accepted.payload().clone() {
        Fact::JobRunning { job, .. } if rng.chance_percent(profile.cancel_race_pct.as_u8()) => {
            coord.request_cancel(job).map_err(SimError::Runtime).map(|_| ())
        }
        Fact::RetryEvidenceRecorded { job, .. } => {
            coord.retry_job(job, accepted.id()).map_err(SimError::Runtime).map(|retried| {
                notify_retried_worker(coord.worker_mut(), retried.payload());
            })
        }
        Fact::SessionStarted { .. }
        | Fact::JobCreated { .. }
        | Fact::CompositeEntered { .. }
        | Fact::CompositeEntryRejected { .. }
        | Fact::CompositeExited { .. }
        | Fact::JobSubmitted { .. }
        | Fact::JobRunning { .. }
        | Fact::JobInDoubt { .. }
        | Fact::JobRetried { .. }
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
        | Fact::ContextUpdated { .. } => Ok(()),
    }
}

fn run_in_memory_twin(
    seed: u64,
    profile: FaultProfile,
) -> Result<(EventLogSnapshot, ContextStore<String>), SimError> {
    DemoScenario::build_workflow().ok_or(SimError::SessionDidNotComplete(TickKind::Idle)).and_then(
        |workflow| {
            let capacity = Capacity::const_new::<4>();
            let worker = DemoScenario::build_worker(SimSeed(seed), profile)
                .with_variable_latency(true)
                .with_hostile_report_pct(Percent::const_new::<25>());
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                DemoScenario::build_catalog(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(capacity, CausalFifoRanker),
                ContextStore::new(),
            );
            let init = sim_context!("goal");
            coord
                .start_session(
                    SessionId::const_new::<1>(),
                    workflow,
                    init,
                    GuardTag::const_new::<1>(),
                )
                .map_err(SimError::Runtime)
                .and_then(|_| {
                    let mut rng = SimRng::from_u64(seed ^ 0x517c_c1b7_2722_0a95);
                    let mut reopens = 0usize;
                    let mut ticks = 0usize;
                    drive_ticks_until_done_dyn(&mut ticks, MAX_FS_TICKS, &mut |tick_count| {
                        *tick_count += 1;
                        coord
                            .tick()
                            .map_err(SimError::Runtime)
                            .and_then(|outcome| classify_sim_tick_outcome(outcome, false, None))
                            .and_then(|step| match step {
                                SimTickStep::Completed(_) => Ok(true),
                                SimTickStep::Continue
                                | SimTickStep::Progressed(_)
                                | SimTickStep::Blocked(_, _) => {
                                    let action = match step {
                                        SimTickStep::Progressed(accepted) => {
                                            handle_in_memory_twin_progressed(
                                                &mut coord, &accepted, profile, &mut rng,
                                            )
                                        }
                                        SimTickStep::Blocked(_, _) => {
                                            let _ = coord.worker_mut().step_delivery();
                                            Ok(())
                                        }
                                        SimTickStep::Continue | SimTickStep::Completed(_) => Ok(()),
                                    };
                                    action.and_then(|()| {
                                        if reopens < MAX_FS_REOPENS
                                            && rng.chance_percent(profile.crash_recover_pct.as_u8())
                                        {
                                            let store = coord.store().clone();
                                            let worker_state = coord.worker().clone();
                                            let contexts = coord.contexts().clone();
                                            let artifacts = coord.artifacts().clone();
                                            Coordinator::recover(
                                                store,
                                                DemoScenario::build_catalog(),
                                                worker_state,
                                                DeterministicEnv::new(),
                                                SchedulerPolicy::new(capacity, CausalFifoRanker),
                                                contexts,
                                            )
                                            .map_err(SimError::Runtime)
                                            .map(
                                                |recovered| {
                                                    coord =
                                                        recovered.with_artifact_store(artifacts);
                                                    reopens += 1;
                                                    false
                                                },
                                            )
                                        } else {
                                            Ok(false)
                                        }
                                    })
                                }
                            })
                    })
                    .and_then(|()| {
                        load_snapshot_for_sim(coord.store())
                            .map(|snap| (snap, coord.contexts().clone()))
                    })
                })
        },
    )
}

fn append_raw_bytes(path: &Path, bytes: &[u8]) -> bool {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .is_ok()
}

fn stage_copied_file(dir: &Path, src: &Path, file_name: &str) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok().map(|()| {
        let target = dir.join(file_name);
        drop(fs::copy(src, &target));
        target
    })
}

fn is_corrupt_log(
    err: Option<symbiote_runtime::StoreError>,
    expected_artifact: symbiote_runtime::PersistedArtifactKind,
    expected_reason: symbiote_runtime::CorruptLogReason,
) -> bool {
    let actual = match err {
        Some(symbiote_runtime::StoreError::CorruptLog { artifact, reason, .. }) => {
            Some((artifact, reason))
        }
        _ => None,
    };
    actual == Some((expected_artifact, expected_reason))
}

fn probe_event_log_corruptions(base_dir: &Path, good_event_log: &Path) -> usize {
    use symbiote_runtime::{CorruptLogReason, PersistedArtifactKind};

    // Valid wire control must open cleanly before any single-field mutation is tested.
    let valid_rejected =
        "{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999},\"reason\":\"x\"}\n";
    let control_dir = base_dir.join("ev-control");
    let control_ok =
        stage_copied_file(&control_dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
            .is_some_and(|target| {
                all_true(&[
                    append_raw_bytes(&target, valid_rejected.as_bytes()),
                    FileEventLogStore::open(&control_dir).is_ok(),
                ])
            });

    let event_corruptions: [(&str, String, CorruptLogReason); 6] = [
        (
            "ev-truncated-line",
            "{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999}\n".to_owned(),
            CorruptLogReason::MalformedJson,
        ),
        (
            "ev-unknown",
            valid_rejected.replace("\"reason\":\"x\"", "\"reason\":\"x\",\"extra\":1"),
            CorruptLogReason::MalformedJson,
        ),
        (
            "ev-dup",
            format!(
                "{valid_rejected}{}",
                valid_rejected.replace("\"reason\":\"x\"", "\"reason\":\"b\"")
            ),
            CorruptLogReason::DuplicateRejectedEventId,
        ),
        ("ev-bad-json", "not-json-at-all\n".to_owned(), CorruptLogReason::MalformedJson),
        (
            "ev-v3-missing-digest",
            "{\"kind\":\"rejected\",\"format_version\":3,\"id\":{\"producer\":2,\"seq\":99999},\"reason\":\"x\"}\n"
                .to_owned(),
            CorruptLogReason::LineDigestMissing,
        ),
        (
            "ev-v3-bad-digest",
            "{\"kind\":\"rejected\",\"format_version\":3,\"id\":{\"producer\":2,\"seq\":99999},\"reason\":\"x\",\"line_digest\":\"sha256:0000000000000000000000000000000000000000000000000000000000000000\"}\n"
                .to_owned(),
            CorruptLogReason::LineDigestMismatch,
        ),
    ];
    let count = event_corruptions
        .iter()
        .filter(|(name, suffix, expected_reason)| {
            let dir = base_dir.join(name);
            stage_copied_file(&dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
                .is_some_and(|target| {
                    all_true(&[
                        append_raw_bytes(&target, suffix.as_bytes()),
                        is_corrupt_log(
                            FileEventLogStore::open(&dir).err(),
                            PersistedArtifactKind::EventLog,
                            *expected_reason,
                        ),
                    ])
                })
        })
        .count();
    usize::from(control_ok) * count
}

fn probe_snapshot_corruptions(base_dir: &Path) -> usize {
    use symbiote_runtime::{CorruptLogReason, PersistedArtifactKind};

    let valid_snap = "{\"next_id\":3,\"entries\":[{\"id\":1,\"context\":[\"a\"]},{\"id\":2,\"context\":[\"b\"]}]}";
    let ctrl_snap = base_dir.join("snap-control.json");
    let snap_ctrl_ok = all_true(&[
        fs::write(&ctrl_snap, valid_snap.as_bytes()).is_ok(),
        load_context_store::<String>(&ctrl_snap).is_ok(),
    ]);

    let snap_corruptions: [(&str, String, CorruptLogReason); 3] = [
        (
            "snap-unknown.json",
            valid_snap.replace("\"next_id\":3,", "\"next_id\":3,\"unexpected\":true,"),
            CorruptLogReason::MalformedJson,
        ),
        (
            "snap-dup-val.json",
            valid_snap.replace("[\"b\"]", "[\"a\"]"),
            CorruptLogReason::InvalidContextStore,
        ),
        (
            "snap-bad-next.json",
            valid_snap.replace("\"next_id\":3", "\"next_id\":1"),
            CorruptLogReason::InvalidContextStore,
        ),
    ];
    let snap_rejected = snap_corruptions
        .iter()
        .filter(|(file_name, body, expected_reason)| {
            let path = base_dir.join(file_name);
            all_true(&[
                fs::write(&path, body.as_bytes()).is_ok(),
                is_corrupt_log(
                    load_context_store::<String>(&path).err(),
                    PersistedArtifactKind::ContextSnapshot,
                    *expected_reason,
                ),
            ])
        })
        .count();

    usize::from(snap_ctrl_ok) * snap_rejected
}

fn probe_context_and_snapshot_corruptions(base_dir: &Path, good_ctx_log: &Path) -> usize {
    use symbiote_runtime::{CorruptLogReason, PersistedArtifactKind};

    // Valid context log wire control must open cleanly before single-field mutations.
    let valid_entry = "{\"kind\":\"entry\",\"id\":9050,\"context\":[\"ctrl\"]}\n";
    let valid_wm = "{\"kind\":\"watermark\",\"next_id\":9051}\n";
    let ctrl_dir = base_dir.join("ctx-control");
    let ctx_ctrl_ok =
        stage_copied_file(&ctrl_dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
            .is_some_and(|target| {
                all_true(&[
                    append_raw_bytes(&target, format!("{valid_entry}{valid_wm}").as_bytes()),
                    FileContextLog::<String>::open(&ctrl_dir).is_ok(),
                ])
            });

    let oversized_items = vec!["\"x\""; 257].join(",");
    let ctx_corruptions: [(&str, String, CorruptLogReason); 7] = [
        (
            "ctx-truncated-line",
            "{\"kind\":\"entry\",\"id\":9000\n".to_owned(),
            CorruptLogReason::MalformedJson,
        ),
        (
            "ctx-unknown",
            valid_wm.replace("9051}", "9051,\"bogus\":true}"),
            CorruptLogReason::MalformedJson,
        ),
        ("ctx-dup-id", valid_entry.replace("9050", "1"), CorruptLogReason::InvalidContextStore),
        (
            "ctx-dup-val",
            format!("{valid_entry}{}", valid_entry.replace("9050", "9051")),
            CorruptLogReason::InvalidContextStore,
        ),
        (
            "ctx-oversized",
            format!("{{\"kind\":\"entry\",\"id\":9200,\"context\":[{oversized_items}]}}\n"),
            CorruptLogReason::MalformedJson,
        ),
        (
            "ctx-v3-missing-digest",
            "{\"kind\":\"entry\",\"format_version\":3,\"id\":9050,\"context\":[\"ctrl\"]}\n"
                .to_owned(),
            CorruptLogReason::LineDigestMissing,
        ),
        (
            "ctx-v3-bad-digest",
            "{\"kind\":\"entry\",\"format_version\":3,\"id\":9050,\"context\":[\"ctrl\"],\"line_digest\":\"sha256:0000000000000000000000000000000000000000000000000000000000000000\"}\n"
                .to_owned(),
            CorruptLogReason::LineDigestMismatch,
        ),
    ];
    let ctx_rejected = ctx_corruptions
        .iter()
        .filter(|(name, suffix, expected_reason)| {
            let dir = base_dir.join(name);
            stage_copied_file(&dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
                .is_some_and(|target| {
                    all_true(&[
                        append_raw_bytes(&target, suffix.as_bytes()),
                        is_corrupt_log(
                            FileContextLog::<String>::open(&dir).err(),
                            PersistedArtifactKind::ContextLog,
                            *expected_reason,
                        ),
                    ])
                })
        })
        .count();

    usize::from(ctx_ctrl_ok) * ctx_rejected + probe_snapshot_corruptions(base_dir)
}

fn probe_disk_corruptions(base_dir: &Path, good_event_log: &Path, good_ctx_log: &Path) -> usize {
    use symbiote_runtime::StoreError;

    // 1. Exclusive OS lock contention on both FileEventLogStore and FileContextLog.
    let ev_lock = FileEventLogStore::open(base_dir).map_or(0, |held_ev| {
        let blocked = matches!(FileEventLogStore::open(base_dir), Err(StoreError::LockHeld));
        drop(held_ev);
        usize::from(blocked)
    });
    let ctx_lock = FileContextLog::<String>::open(base_dir).map_or(0, |(mut held_ctx, _)| {
        let blocked = matches!(FileContextLog::<String>::open(base_dir), Err(StoreError::LockHeld));
        // Valid watermark persistence round-trip on live FileContextLog.
        let wm_ok = held_ctx.persist_watermark(Some(ContextId::const_new::<9999>())).is_ok();
        drop(held_ctx);
        usize::from(blocked) + usize::from(wm_ok)
    });

    ev_lock
        + ctx_lock
        + probe_event_log_corruptions(base_dir, good_event_log)
        + probe_context_and_snapshot_corruptions(base_dir, good_ctx_log)
        + probe_event_log_tamper_and_duplicates(base_dir, good_event_log)
        + probe_readonly_and_context_bijection(base_dir, good_event_log, good_ctx_log)
}

fn probe_readonly_and_context_bijection(
    base_dir: &Path,
    good_event_log: &Path,
    good_ctx_log: &Path,
) -> usize {
    // 8. Lock-free read-only reports torn trailing lines and writable open safely auto-truncates them.
    let ev_torn_dir = base_dir.join("ev-torn");
    let ev_torn =
        stage_copied_file(&ev_torn_dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
            .is_some_and(|target| {
                let clean_len = fs::metadata(&target).map_or(0, |m| m.len());
                all_true(&[
                    append_raw_bytes(
                        &target,
                        b"{\"kind\":\"rejected\",\"id\":{\"producer\":2,\"seq\":99999}",
                    ),
                    FileEventLogStore::load_snapshot_readonly_with_health(&ev_torn_dir)
                        .is_ok_and(|(_, health)| health.is_torn()),
                    FileEventLogStore::open(&ev_torn_dir).is_ok(),
                    fs::metadata(&target).map(|m| m.len()).ok() == Some(clean_len),
                ])
            });

    let ctx_torn_dir = base_dir.join("ctx-torn");
    let ctx_torn =
        stage_copied_file(&ctx_torn_dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
            .is_some_and(|target| {
                let clean_len = fs::metadata(&target).map_or(0, |m| m.len());
                all_true(&[
                    append_raw_bytes(&target, b"{\"kind\":\"entry\",\"id\":9000"),
                    FileContextLog::<String>::load_readonly_with_health(&ctx_torn_dir)
                        .is_ok_and(|(_, health)| health.is_torn()),
                    FileContextLog::<String>::open(&ctx_torn_dir).is_ok(),
                    fs::metadata(&target).map(|m| m.len()).ok() == Some(clean_len),
                ])
            });

    let missing_ro =
        SessionPersistence::open_readonly(base_dir.join("missing-dir-does-not-exist")).is_err();

    // 9. Stale watermark clamps upward safely on reopen without failing.
    let wm_dir = base_dir.join("ctx-wm-clamp");
    let wm_clamp =
        stage_copied_file(&wm_dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
            .is_some_and(|target| {
                let suffix = b"{\"kind\":\"entry\",\"id\":9200,\"context\":[\"wm-x\"]}\n{\"kind\":\"watermark\",\"next_id\":1}\n";
                all_true(&[
                    append_raw_bytes(&target, suffix),
                    FileContextLog::<String>::open(&wm_dir).is_ok_and(|(log, store)| {
                        all_true(&[
                            store.next_id() == Some(ContextId::const_new::<9201>()),
                            log.dir() == wm_dir,
                            log.path() == target,
                            !log.is_empty(),
                            !log.is_poisoned(),
                            log.len() == store.len(),
                        ])
                    }),
                ])
            });

    // 10. Live FileContextLog write-side bijection rejects duplicate IDs and duplicate values.
    let bio_dir = base_dir.join("ctx-write-bijection");
    let bio_count =
        stage_copied_file(&bio_dir, good_ctx_log, symbiote_runtime::CONTEXT_LOG_FILE_NAME)
            .and_then(|_| FileContextLog::<String>::open(&bio_dir).ok())
            .and_then(|(log, store)| {
                store
                    .entries()
                    .first()
                    .cloned()
                    .zip(Context::try_new(vec!["fresh-unique-val".to_owned()]).ok())
                    .map(|(existing, fresh_ctx)| (log, existing, fresh_ctx))
            })
            .map_or(0, |(mut log, (existing_id, existing_ctx), fresh_ctx)| {
                let dup_id = log.persist_context(existing_id, &fresh_ctx)
                    == Err(symbiote_runtime::StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::DuplicateContextId(
                            existing_id,
                        ),
                    ));
                let dup_val = log.persist_context(ContextId::const_new::<9500>(), &existing_ctx)
                    == Err(symbiote_runtime::StoreError::ContextIntegrity(
                        symbiote_runtime::StoreContextIntegrityError::DuplicateContextValue {
                            existing: existing_id,
                        },
                    ));
                usize::from(dup_id) + usize::from(dup_val)
            });

    usize::from(ev_torn)
        + usize::from(ctx_torn)
        + usize::from(missing_ro)
        + usize::from(wm_clamp)
        + bio_count
}

fn probe_event_log_tamper_and_duplicates(base_dir: &Path, good_event_log: &Path) -> usize {
    use symbiote_runtime::{CorruptLogReason, PersistedArtifactKind, StoreError, StorePathError};

    // 5. Empty-path rejection probes.
    let empty_path = Path::new("");
    let empty_probes = usize::from(matches!(
        FileEventLogStore::open(empty_path),
        Err(StoreError::InvalidPath(StorePathError::EmptyPath))
    )) + usize::from(matches!(
        FileContextLog::<String>::open(empty_path),
        Err(StoreError::InvalidPath(StorePathError::EmptyPath))
    )) + usize::from(matches!(
        SessionPersistence::open(empty_path),
        Err(StoreError::InvalidPath(StorePathError::EmptyPath))
    ));

    // 6. Accepted-event JSONL tampering: duplicate V3 line and tampered causal depth both fail line-digest chain verification.
    let tamper_probes = fs::read_to_string(good_event_log).ok().map_or(0, |raw_log| {
        raw_log.lines().next().map_or(0, |first_line| {
            let dup_dir = base_dir.join("ev-dup-accepted");
            let dup_ok = fs::create_dir_all(&dup_dir).is_ok_and(|()| {
                let target = dup_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
                let body = format!("{first_line}\n{first_line}\n");
                all_true(&[
                    fs::write(&target, body.as_bytes()).is_ok(),
                    matches!(
                        FileEventLogStore::open(&dup_dir),
                        Err(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::LineDigestMismatch,
                            ..
                        })
                    ),
                ])
            });
            let depth_dir = base_dir.join("ev-bad-depth");
            let depth_ok = fs::create_dir_all(&depth_dir).is_ok_and(|()| {
                let target = depth_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
                let tampered = first_line.replacen("\"depth\":0", "\"depth\":9", 1);
                let body = format!("{tampered}\n");
                all_true(&[
                    tampered != first_line,
                    fs::write(&target, body.as_bytes()).is_ok(),
                    matches!(
                        FileEventLogStore::open(&depth_dir),
                        Err(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::LineDigestMismatch,
                            ..
                        })
                    ),
                ])
            });
            usize::from(dup_ok) + usize::from(depth_ok)
        })
    });

    // 7. Live duplicate-id / idempotent-rejection checks and accessors on a copied store.
    let live_probe_dir = base_dir.join("ev-live-probe");
    let live_probes =
        stage_copied_file(&live_probe_dir, good_event_log, symbiote_runtime::EVENT_LOG_FILE_NAME)
            .and_then(|target| FileEventLogStore::open(&live_probe_dir).ok().map(|s| (target, s)))
            .map_or(0, |(target, mut store)| {
                let accessors_ok = all_true(&[
                    store.dir() == live_probe_dir,
                    store.path() == target,
                    !store.is_empty(),
                    !store.is_poisoned(),
                    !store.accepted().is_empty(),
                ]);
                let _ = store.rejected_reasons().len();
                let ev_checks = store.accepted().first().cloned().map_or(0, |first_ev| {
                    let dup_acc = matches!(
                        store.persist_accepted(&first_ev),
                        Err(symbiote_runtime::StoreError::DuplicateEvent(_))
                    );
                    let dup_rej = matches!(
                        store.persist_rejected(first_ev.id(), "dup-against-accepted"),
                        Err(symbiote_runtime::StoreError::DuplicateEvent(_))
                    );
                    let idem_rej = symbiote_event_log::EventId::try_new(9, 7777).is_ok_and(|id| {
                        all_true(&[
                            store.persist_rejected(id, "first").is_ok(),
                            store.persist_rejected(id, "second-idempotent").is_ok(),
                        ])
                    });
                    usize::from(dup_acc) + usize::from(dup_rej) + usize::from(idem_rej)
                });
                usize::from(accessors_ok) * ev_checks
            });

    empty_probes + tamper_probes + live_probes
}

/// Execute `DemoScenario` backed by real on-disk [`SessionPersistence`]
/// (`FileEventLogStore` + `FileContextLog`) across mid-flight drop/reopen cycles,
/// verify exact parity against an `InMemoryEventLogStore` twin, verify
/// `contexts.json` atomic snapshot round-trips, probe 15 on-disk corruption/lock
/// failure modes fail-closed, and verify `replay_with_contexts` confluence.
///
/// # Errors
///
/// Returns [`SimError`] if disk persistence, recovery, parity, snapshot round-trip,
/// or context-verified replay confluence fail.
pub fn run_file_store_chaos(
    seed: u64,
    profile: FaultProfile,
) -> Result<FileStoreChaosReport, SimError> {
    run_file_store_chaos_in(
        &std::env::temp_dir(),
        seed,
        profile,
        &TEMP_DIR_SEQ,
        MAX_TEMP_DIR_ATTEMPTS,
    )
}

fn run_file_store_chaos_in(
    base: &Path,
    seed: u64,
    profile: FaultProfile,
    counter: &AtomicU64,
    max_attempts: usize,
) -> Result<FileStoreChaosReport, SimError> {
    let temp = TempSessionDir::create_in(base, "fs-chaos", seed, counter, max_attempts)?;
    let live_dir = temp.path().join("live");
    let mut failure = None;
    let expected_ctx: Vec<String> = EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let outcome = SessionPersistence::open(&live_dir).ok().and_then(|persistence| {
        let empty_ok = persistence.load_contexts::<String>().is_ok_and(|s| s.is_empty());
        record_check(&mut failure, empty_ok, "empty_contexts_json");
        run_disk_backed_demo(&persistence, seed, profile, MAX_FS_TICKS).ok().and_then(|disk| {
            record_check(
                &mut failure,
                all_true(&[disk.final_context_items == expected_ctx, disk.splices_admitted == 2]),
                "disk_demo_context",
            );
            persistence.open_event_log().ok().and_then(|s| load_snapshot_for_sim(&s).ok()).and_then(
                |reopened_snap| {
                    persistence.open_context_log::<String>().ok().and_then(
                        |(_ctx_log, reopened_contexts)| {
                            record_check(
                                &mut failure,
                                all_true(&[
                                    reopened_snap == disk.snapshot,
                                    reopened_contexts.entries() == disk.contexts.entries(),
                                ]),
                                "disk_reopen",
                            );
                            let roundtrip_ok = persistence
                                .save_contexts(&disk.contexts)
                                .and_then(|()| persistence.load_contexts::<String>())
                                .is_ok_and(|loaded| loaded.entries() == disk.contexts.entries());
                            record_check(&mut failure, roundtrip_ok, "contexts_json_round_trip");
                            let parity_ok = run_in_memory_twin(seed, profile).is_ok_and(
                                |(mem_snap, mem_contexts)| {
                                    all_true(&[
                                        mem_snap == disk.snapshot,
                                        mem_contexts.entries() == disk.contexts.entries(),
                                    ])
                                },
                            );
                            record_check(&mut failure, parity_ok, "disk_vs_memory_parity");
                            verify_replay_confluence_with_contexts(
                                &reopened_snap,
                                &reopened_contexts,
                                seed ^ 0x369d_ea0f_31a5_3f85,
                                8,
                            )
                            .ok()
                            .map(|conf| {
                                let corruption_probes_rejected = probe_disk_corruptions(
                                    temp.path(),
                                    &persistence.event_log_path(),
                                    &persistence.context_log_path(),
                                );
                                FileStoreChaosReport {
                                    seed: SimSeed(seed),
                                    ticks: disk.ticks,
                                    disk_reopens: disk.disk_reopens,
                                    splices_admitted: disk.splices_admitted,
                                    reports_refused: disk.reports_refused,
                                    in_memory_parity_verified: true,
                                    contexts_snapshot_round_trip_verified: true,
                                    corruption_probes_rejected,
                                    confluence_trials_passed: conf.trials_passed,
                                    final_context_items: disk.final_context_items,
                                }
                            })
                        },
                    )
                },
            )
        })
    });
    record_check(&mut failure, outcome.is_some(), "file_store_chaos_pipeline");
    finish_oracle(failure).map(|()| {
        outcome.unwrap_or(FileStoreChaosReport {
            seed: SimSeed(seed),
            ticks: 0,
            disk_reopens: 0,
            splices_admitted: 0,
            reports_refused: 0,
            in_memory_parity_verified: false,
            contexts_snapshot_round_trip_verified: false,
            corruption_probes_rejected: 0,
            confluence_trials_passed: 0,
            final_context_items: Vec::new(),
        })
    })
}

/// Verification summary returned by [`run_durable_artifact_and_hostile_fs_track`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableArtifactHostileFsReport {
    /// Seed controlling payload generation, multi-crash schedule, and confluence checks.
    pub seed: SimSeed,
    /// Number of mid-flight crash/reopen cycles survived in the multi-crash session.
    pub disk_reopens: usize,
    /// Number of payloads verified identically across `FileArtifactStore`, `InMemoryArtifactStore`,
    /// and a reopened read-only artifact store.
    pub artifact_payloads_verified: usize,
    /// Number of torn-tail JSONL probes rejected fail-closed.
    pub torn_tail_probes_rejected: usize,
    /// Number of hostile artifact-store and format-version probes rejected fail-closed.
    pub hostile_artifact_probes_rejected: usize,
    /// Randomized causal linearizations verified via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
}

fn append_torn_bytes(dir: &Path, source: &Path, file_name: &str, torn: &[u8]) -> bool {
    stage_copied_file(dir, source, file_name).is_some_and(|target| {
        OpenOptions::new().append(true).open(&target).is_ok_and(|mut f| f.write_all(torn).is_ok())
    })
}

fn probe_torn_tail_jsonl(
    probe_root: &Path,
    good_event_log: &Path,
    good_context_log: &Path,
    expected_snap: &EventLogSnapshot,
    expected_contexts: &ContextStore<String>,
) -> usize {
    let ev_dir = probe_root.join("torn-event-tail");
    let ev_staged = append_torn_bytes(
        &ev_dir,
        good_event_log,
        symbiote_runtime::EVENT_LOG_FILE_NAME,
        b"{\"id\":{\"stream\":1,\"seq\":9999},\"payload\":",
    );
    let ev_ro = SessionPersistence::open_readonly(&ev_dir)
        .and_then(|ro| ro.load_readonly_event_log_snapshot_with_health())
        .is_ok_and(|(snap, health)| {
            all_true(&[snap == *expected_snap, health == LogTailHealth::TornTrailingLine])
        });
    let ev_heal = FileEventLogStore::open(&ev_dir)
        .and_then(|s| s.load_snapshot())
        .is_ok_and(|snap| snap == *expected_snap);

    let ctx_dir = probe_root.join("torn-context-tail");
    let ctx_staged = append_torn_bytes(
        &ctx_dir,
        good_context_log,
        symbiote_runtime::CONTEXT_LOG_FILE_NAME,
        b"{\"id\":999999,\"items\":[\"torn",
    );
    let ctx_ro = SessionPersistence::open_readonly(&ctx_dir)
        .and_then(|ro| ro.load_readonly_contexts_with_health::<String>())
        .is_ok_and(|(ctxs, health)| {
            all_true(&[
                ctxs.entries() == expected_contexts.entries(),
                health == LogTailHealth::TornTrailingLine,
            ])
        });
    let ctx_heal = SessionPersistence::open(&ctx_dir)
        .and_then(|p| p.open_context_log::<String>())
        .is_ok_and(|(_log, ctxs)| ctxs.entries() == expected_contexts.entries());

    usize::from(all_true(&[ev_staged, ev_ro, ev_heal]))
        + usize::from(all_true(&[ctx_staged, ctx_ro, ctx_heal]))
}

fn verify_artifact_store_parity(
    base_dir: &Path,
    seed: u64,
    failure: &mut Option<&'static str>,
) -> usize {
    let mut rng = SimRng::from_u64(seed ^ 0x9e37_79b9_7f4a_7c15);
    let art_session_dir = base_dir.join("artifact-parity");
    let opened =
        SessionPersistence::open(&art_session_dir).and_then(|p| p.open_artifact_store()).ok();
    record_check(failure, opened.is_some(), "artifact_store_open");
    opened.map_or(0, |mut file_store| {
        let mut mem_store = InMemoryArtifactStore::new();
        let mut payloads: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"{\"format_version\":1,\"note\":\"ok\"}".to_vec(),
            vec![0x00, 0xFF, 0x7F, 0x80, 0x01, 0x42],
        ];
        for _ in 0..5usize {
            let len = 8 + rng.next_usize_below(48);
            payloads.push((0..len).map(|_| rng.next_u64().to_le_bytes()[0]).collect());
        }

        let mut stored: Vec<(ArtifactDigest, Vec<u8>)> = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let fd1 = file_store.put(&payload).ok();
            let fd2 = file_store.put(&payload).ok();
            let md = mem_store.put(&payload).ok();
            record_check(
                failure,
                all_true(&[fd1.is_some(), fd1 == fd2, fd1 == md]),
                "artifact_digest_parity",
            );
            stored.extend(fd1.map(|digest| (digest, payload)));
        }

        let ro_opt = SessionPersistence::open_readonly(&art_session_dir).ok();
        record_check(failure, ro_opt.is_some(), "artifact_store_ro_open");
        let _ = ro_opt.map(|ro| {
            let ro_store = ro.open_readonly_artifact_store();
            for (digest, expected_bytes) in &stored {
                record_check(
                    failure,
                    all_true(&[
                        file_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                        mem_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                        ro_store.get(digest) == ArtifactLookup::Available(expected_bytes.clone()),
                    ]),
                    "artifact_read_parity",
                );
            }
        });
        stored.len()
    })
}

fn probe_hostile_artifact_store(base_dir: &Path, failure: &mut Option<&'static str>) -> usize {
    let hostile_session = base_dir.join("artifact-hostile");
    let opened =
        SessionPersistence::open(&hostile_session).and_then(|p| p.open_artifact_store()).ok();
    record_check(failure, opened.is_some(), "hostile_artifact_open");
    opened.map_or(0, |mut store| {
        let hostile_dir = hostile_session.join(symbiote_runtime::ARTIFACTS_DIR_NAME);

        let missing_ok = ArtifactDigest::try_new("00000000000000000000000000000001".to_owned())
            .is_ok_and(|d| {
                store.get(&d) == ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
            });

        let tamper_ok = store.put(b"authentic-payload").is_ok_and(|d| {
            all_true(&[
                fs::write(hostile_dir.join(d.as_str()), b"tampered-payload!").is_ok(),
                store.get(&d) == ArtifactLookup::Unavailable(ArtifactStatus::Invalid),
            ])
        });

        let blocker_ok = ArtifactDigest::try_new("00000000000000000000000000000002".to_owned())
            .is_ok_and(|d| {
                all_true(&[
                    fs::create_dir(hostile_dir.join(d.as_str())).is_ok(),
                    matches!(store.get(&d), ArtifactLookup::Unavailable(_)),
                ])
            });

        let max_bytes = FileArtifactStore::DEFAULT_MAX_ARTIFACT_BYTES;
        let oversized = vec![b'X'; max_bytes + 1];
        let oversize_ok =
            matches!(store.put(&oversized), Err(ArtifactStoreError::PayloadTooLarge { .. }));

        let future_desc = br#"{"format_version":999,"provider":"sim","model":"m","pattern":null}"#;
        let version_ok = ProducerDescriptor::decode_json(future_desc).is_err();

        let hostile_rejected = usize::from(missing_ok)
            + usize::from(tamper_ok)
            + usize::from(blocker_ok)
            + usize::from(oversize_ok)
            + usize::from(version_ok);
        record_check(failure, hostile_rejected == 5, "hostile_artifact_probes_all_rejected");
        hostile_rejected
    })
}

/// Run the durable multi-crash, torn-tail JSONL, and `FileArtifactStore` parity
/// + hostile-FS damage track.
///
/// # Errors
///
/// Returns [`SimError`] if durable recovery, replay confluence, torn-tail
/// rejection, artifact-store parity, or hostile damage probes fail.
pub fn run_durable_artifact_and_hostile_fs_track(
    seed: u64,
) -> Result<DurableArtifactHostileFsReport, SimError> {
    let mut failure = None;
    let temp_opt = TempSessionDir::create_in(
        &std::env::temp_dir(),
        "artifact-hostile-fs",
        seed,
        &TEMP_DIR_SEQ,
        MAX_TEMP_DIR_ATTEMPTS,
    )
    .ok();
    record_check(&mut failure, temp_opt.is_some(), "artifact_temp_dir");
    let counts = temp_opt.map_or((0, 0, 0, 0, 0), |temp| {
        let live_dir = temp.path().join("live");
        let mut profile = FaultProfile::chaos();
        profile.crash_recover_pct = Percent::const_new::<40>();
        profile.store_fault_pct = Percent::ZERO;

        let live = SessionPersistence::open(&live_dir).ok().and_then(|persistence| {
            run_disk_backed_demo(&persistence, seed, profile, MAX_FS_TICKS).ok().and_then(|disk| {
                persistence
                    .open_event_log()
                    .ok()
                    .and_then(|s| load_snapshot_for_sim(&s).ok())
                    .and_then(|reopened_snap| {
                        persistence.open_context_log::<String>().ok().and_then(
                            |(_ctx_log, reopened_contexts)| {
                                verify_replay_confluence_with_contexts(
                                    &reopened_snap,
                                    &reopened_contexts,
                                    seed ^ 0x1357_9bdf_2468_ace0,
                                    4,
                                )
                                .ok()
                                .map(|conf| {
                                    (
                                        persistence,
                                        disk.disk_reopens,
                                        reopened_snap,
                                        reopened_contexts,
                                        conf.trials_passed,
                                    )
                                })
                            },
                        )
                    })
            })
        });
        record_check(&mut failure, live.is_some(), "artifact_live_reopen_confluence");
        let (disk_reopens, torn_tail_probes_rejected, confluence_trials_passed) = live.map_or(
            (0, 0, 0),
            |(persistence, reopens, reopened_snap, reopened_contexts, trials)| {
                let torn = probe_torn_tail_jsonl(
                    temp.path(),
                    &persistence.event_log_path(),
                    &persistence.context_log_path(),
                    &reopened_snap,
                    &reopened_contexts,
                );
                record_check(&mut failure, torn == 2, "torn_tail_probes_rejected");
                (reopens, torn, trials)
            },
        );
        let artifact_payloads_verified =
            verify_artifact_store_parity(temp.path(), seed, &mut failure);
        let hostile_artifact_probes_rejected =
            probe_hostile_artifact_store(temp.path(), &mut failure);
        (
            disk_reopens,
            artifact_payloads_verified,
            torn_tail_probes_rejected,
            hostile_artifact_probes_rejected,
            confluence_trials_passed,
        )
    });

    finish_oracle(failure).map(|()| DurableArtifactHostileFsReport {
        seed: SimSeed(seed),
        disk_reopens: counts.0,
        artifact_payloads_verified: counts.1,
        torn_tail_probes_rejected: counts.2,
        hostile_artifact_probes_rejected: counts.3,
        confluence_trials_passed: counts.4,
    })
}

/// Verification summary returned by [`run_power_loss_chaos_track`].
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerLossChaosReport {
    /// Seed controlling directory durability mode, crash sampling, and replay checks.
    pub seed: SimSeed,
    /// Directory durability model exercised (`Posix` on even seeds, `Journaled` on odd seeds).
    pub dir_order: crate::power_loss::DirOrder,
    /// Number of sampled post-power-loss disk images recovered and driven to completion.
    pub crash_images_recovered: usize,
    /// Number of `StorageFull` (`ENOSPC`) sync-failure probes verified fail-closed with clean retry.
    pub enospc_probes_verified: usize,
    /// Total randomized causal linearizations verified across recovered sessions.
    pub confluence_trials_passed: usize,
}

#[cfg(unix)]
fn sorted_dir_names(dir: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<std::ffi::OsString> = fs::read_dir(dir)
        .ok()
        .map_or_default(|rd| rd.flatten().map(|entry| entry.file_name()).collect());
    names.sort();
    names
}

#[cfg(unix)]
fn fail_first_sync_storage_full<R>(body: impl FnOnce() -> R) -> R {
    use std::cell::Cell;
    use std::rc::Rc;

    use symbiote_runtime::sync_probe::with_sync;

    let fail_first = Rc::new(Cell::new(true));
    let fail_flag = Rc::clone(&fail_first);
    with_sync(
        Rc::new(move |_| {
            if fail_flag.replace(false) {
                Err(io::Error::from(io::ErrorKind::StorageFull))
            } else {
                Ok(())
            }
        }),
        body,
    )
}

#[cfg(unix)]
fn probe_enospc_logs(
    persistence: &SessionPersistence<crate::ports::SimTempIdPort>,
    enospc_dir: &Path,
    failure: &mut Option<&'static str>,
) -> usize {
    use symbiote_event_log::EventId;

    use crate::oracle::{EnospcProbeOutcome, verify_enospc_probe_outcome};
    use crate::power_loss::is_sync_explained_error;

    let ev_store_opt = persistence.open_event_log().ok();
    let eid_opt = EventId::try_new(1, 1).ok();
    record_check(
        failure,
        all_true(&[ev_store_opt.is_some(), eid_opt.is_some()]),
        "enospc_ev_setup",
    );
    let mut verified = ev_store_opt.zip(eid_opt).map_or(0, |(mut ev_store, eid)| {
        let before = sorted_dir_names(enospc_dir);
        let full_res =
            fail_first_sync_storage_full(|| ev_store.persist_rejected(eid, "enospc-probe"));
        let explained = full_res.as_ref().err().is_some_and(|err| {
            is_sync_explained_error(&SimError::Runtime(RuntimeError::Store(*err)))
        });
        let no_leftover = sorted_dir_names(enospc_dir) == before;
        let retry_ok = ev_store.persist_rejected(eid, "enospc-probe").is_ok();
        drop(ev_store);
        let reopen_ok = persistence
            .open_event_log()
            .and_then(|s| s.load_snapshot())
            .is_ok_and(|snap| snap.rejected == vec![eid]);
        let outcome = EnospcProbeOutcome {
            full_disk_write: full_res,
            no_leftover_files: no_leftover,
            retry_after_free_ok: retry_ok,
            reopen_parity_ok: reopen_ok,
        };
        record_check(
            failure,
            all_true(&[explained, verify_enospc_probe_outcome(outcome).is_ok()]),
            "enospc_event_log_probe",
        );
        1
    });

    let ctx_open = persistence.open_context_log::<String>().ok();
    let ctx_val = Context::try_new(vec!["enospc-ctx".to_owned()]).ok();
    record_check(failure, all_true(&[ctx_open.is_some(), ctx_val.is_some()]), "enospc_ctx_setup");
    verified += ctx_open.zip(ctx_val).map_or(0, |((mut ctx_log, _), ctx)| {
        let cid = ContextId::const_new::<1>();
        let before = sorted_dir_names(enospc_dir);
        let full_res = fail_first_sync_storage_full(|| ctx_log.persist_context(cid, &ctx));
        let no_leftover = sorted_dir_names(enospc_dir) == before;
        let retry_ok = ctx_log.persist_context(cid, &ctx).is_ok();
        drop(ctx_log);
        let reopen_ok = persistence
            .open_context_log::<String>()
            .is_ok_and(|(_, store)| store.get(cid) == Some(&ctx));
        let outcome = EnospcProbeOutcome {
            full_disk_write: full_res,
            no_leftover_files: no_leftover,
            retry_after_free_ok: retry_ok,
            reopen_parity_ok: reopen_ok,
        };
        record_check(
            failure,
            verify_enospc_probe_outcome(outcome).is_ok(),
            "enospc_context_log_probe",
        );
        1
    });
    verified
}

#[cfg(unix)]
fn probe_enospc_storage_full_on_persistence(
    base_dir: &Path,
    failure: &mut Option<&'static str>,
) -> usize {
    use core::num::NonZeroU32;
    use std::rc::Rc;

    use symbiote_runtime::sync_probe::with_sync;

    use crate::oracle::{EnospcProbeOutcome, verify_enospc_probe_outcome};
    use crate::ports::SimTempIdPort;

    let enospc_dir = base_dir.join("enospc");
    let temp_port = SimTempIdPort::new(&enospc_dir, NonZeroU32::MIN);
    let opened = SessionPersistence::open_with_temp_id(&enospc_dir, temp_port).ok();
    record_check(failure, opened.is_some(), "enospc_open_persistence");
    opened.map_or(0, |persistence| {
        let mut verified = probe_enospc_logs(&persistence, &enospc_dir, failure);

        let mut contexts: ContextStore<String> = ContextStore::new();
        let _ = Context::try_new(vec!["snap-item".to_owned()]).map(|c| contexts.intern(c));
        let before = sorted_dir_names(&enospc_dir);
        let full_res =
            with_sync(Rc::new(|_| Err(io::Error::from(io::ErrorKind::StorageFull))), || {
                persistence.save_contexts(&contexts)
            });
        let no_leftover = sorted_dir_names(&enospc_dir) == before;
        let retry_ok = persistence.save_contexts(&contexts).is_ok();
        let reopen_ok =
            persistence.load_contexts::<String>().is_ok_and(|loaded| loaded == contexts);
        let outcome = EnospcProbeOutcome {
            full_disk_write: full_res,
            no_leftover_files: no_leftover,
            retry_after_free_ok: retry_ok,
            reopen_parity_ok: reopen_ok,
        };
        record_check(
            failure,
            verify_enospc_probe_outcome(outcome).is_ok(),
            "enospc_save_contexts_probe",
        );
        verified += 1;
        verified
    })
}

#[cfg(unix)]
type PowerCrashCoordinator = Coordinator<
    String,
    FileEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    CausalFifoRanker,
    FileContextLog,
    InMemoryArtifactStore,
>;

#[cfg(unix)]
fn reconcile_power_crash_in_flight_jobs(
    coord: &mut PowerCrashCoordinator,
    snap: &EventLogSnapshot,
    failure: &mut Option<&'static str>,
) {
    let unowned: Vec<(symbiote_kernel::JobId, symbiote_kernel::JobPhase)> = snap
        .accepted
        .iter()
        .filter_map(|acc| match acc.payload() {
            Fact::JobCreated { job, .. } => coord.view().job(*job).map(|rec| (*job, rec.phase())),
            Fact::SessionStarted { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::JobRetried { .. }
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
        })
        .collect();
    for (job_id, phase) in unowned {
        let is_in_flight = matches!(
            phase,
            symbiote_kernel::JobPhase::Submitted | symbiote_kernel::JobPhase::Running
        );
        let needs_retry = is_in_flight || phase == symbiote_kernel::JobPhase::InDoubt;
        if is_in_flight {
            record_check(failure, coord.mark_in_doubt(job_id).is_ok(), "power_crash_mark_in_doubt");
        }
        if needs_retry {
            let ev_id =
                coord.view().current_retry_evidence(job_id).first().copied().or_else(|| {
                    coord
                        .record_retry_evidence(
                            job_id,
                            symbiote_kernel::RetrySafetyEvidence::explicit_policy(
                                symbiote_kernel::RetryWitnessId::from(job_id),
                            ),
                        )
                        .ok()
                        .map(|acc| acc.id())
                });
            let retried_ok = ev_id.is_some_and(|eid| coord.retry_job(job_id, eid).is_ok());
            record_check(failure, retried_ok, "power_crash_retry_in_doubt");
        }
    }
}

#[cfg(unix)]
fn recover_and_finish_power_crash(
    crash: &crate::power_loss::PowerCrash,
    crash_dir: &Path,
    seed: u64,
    expected_items: &[String],
    failure: &mut Option<&'static str>,
) -> usize {
    use core::num::NonZeroU32;

    use crate::ports::SimTempIdPort;

    record_check(failure, crash.write_to(crash_dir).is_ok(), "power_crash_materialize");
    let temp_port = SimTempIdPort::new(crash_dir, NonZeroU32::MIN);
    let session_dir = crash_dir.join("session");
    let opened = SessionPersistence::open_with_temp_id(&session_dir, temp_port).ok();
    record_check(failure, opened.is_some(), "power_crash_reopen");
    opened.map_or(0, |persistence| {
        let state = persistence.open_event_log().ok().and_then(|ev| {
            ev.load_snapshot().ok().and_then(|snap| {
                persistence
                    .open_context_log::<String>()
                    .ok()
                    .map(|(ctx_log, ctx_store)| (ev, snap, ctx_log, ctx_store))
            })
        });
        record_check(failure, state.is_some(), "power_crash_load_logs");
        state.map_or(0, |(ev_store, snap, ctx_log, ctx_store)| {
            record_check(
                failure,
                snap.accepted.len() >= crash.acknowledged(),
                "power_crash_acknowledged_facts_preserved",
            );
            if snap.accepted.is_empty() {
                return 0;
            }
            let worker = DemoScenario::build_worker(SimSeed(seed ^ 0xbeef), FaultProfile::clean());
            let recovered = Coordinator::recover_with_context_sink(
                ev_store,
                DemoScenario::build_catalog(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ctx_store,
                ctx_log,
            )
            .ok();
            record_check(failure, recovered.is_some(), "power_crash_coordinator_recover");
            recovered.map_or(0, |mut coord| {
                reconcile_power_crash_in_flight_jobs(&mut coord, &snap, failure);
                let mut exit_tokens = Vec::new();
                for _ in 0..MAX_FS_TICKS {
                    match coord.tick().ok() {
                        Some(TickOutcome::Completed(tokens)) => {
                            exit_tokens = tokens;
                            break;
                        }
                        Some(TickOutcome::Progressed(accepted)) => {
                            notify_retried_worker(coord.worker_mut(), accepted.payload());
                        }
                        Some(
                            TickOutcome::Blocked(_)
                            | TickOutcome::ReportRefused { .. }
                            | TickOutcome::ReportDropped { .. }
                            | TickOutcome::Stuck(_)
                            | TickOutcome::Idle,
                        )
                        | None => {
                            let _ = coord.worker_mut().step_delivery();
                        }
                    }
                }
                let final_items = exit_tokens
                    .first()
                    .and_then(|tok| coord.contexts().get(*tok.data()))
                    .map_or_default(|c| c.items().to_vec());
                let final_snap = load_snapshot_for_sim(coord.store()).ok();
                let conf = final_snap
                    .as_ref()
                    .and_then(|s| {
                        verify_replay_confluence_with_contexts(
                            s,
                            coord.contexts(),
                            seed ^ 0x4242,
                            4,
                        )
                        .ok()
                    })
                    .map_or(0, |r| r.trials_passed);
                record_check(
                    failure,
                    all_true(&[
                        final_items == expected_items,
                        check_no_stranded_jobs(coord.view()).is_ok(),
                        check_worker_ownership_on_completion(coord.worker(), coord.view()).is_ok(),
                        conf == 4,
                    ]),
                    "power_crash_resumed_completion",
                );
                conf
            })
        })
    })
}

#[cfg(unix)]
fn record_live_power_loss_crashes(
    live_root: &Path,
    dir_order: crate::power_loss::DirOrder,
    seed: u64,
    failure: &mut Option<&'static str>,
) -> Vec<crate::power_loss::PowerCrash> {
    use core::num::NonZeroU32;

    use crate::ports::SimTempIdPort;
    use crate::power_loss::PowerRecorder;

    let session_dir = live_root.join("session");
    let root_ok = fs::create_dir_all(&session_dir).is_ok();
    let recorder_opt = PowerRecorder::with_order(live_root, dir_order, seed, 3).ok();
    let workflow_opt = DemoScenario::build_workflow();
    let init_opt = Context::try_new(vec!["goal".to_owned()]).ok();
    record_check(
        failure,
        all_true(&[root_ok, recorder_opt.is_some(), workflow_opt.is_some(), init_opt.is_some()]),
        "power_loss_live_setup",
    );
    recorder_opt.zip(workflow_opt.zip(init_opt)).map_or_else(
        Vec::new,
        |(recorder, (workflow, init_ctx))| {
            let temp_port = std::sync::Arc::new(SimTempIdPort::new(&session_dir, NonZeroU32::MIN));
            let opened = recorder
                .run(|| SessionPersistence::open_with_temp_id(&session_dir, temp_port))
                .ok();
            record_check(failure, opened.is_some(), "power_loss_open_session");
            let () = opened.map_or((), |persistence| {
                let parts = recorder
                    .run(|| {
                        persistence.open_event_log().and_then(|ev| {
                            persistence.open_context_log::<String>().and_then(
                                |(ctx_log, ctx_store)| {
                                    persistence
                                        .open_artifact_store()
                                        .map(|art| (ev, ctx_log, ctx_store, art))
                                },
                            )
                        })
                    })
                    .ok();
                record_check(failure, parts.is_some(), "power_loss_open_stores");
                let () = parts.map_or((), |(ev_store, ctx_log, ctx_store, mut art_store)| {
                    let worker = DemoScenario::build_worker(SimSeed(seed), FaultProfile::clean());
                    let mut coord = Coordinator::with_context_sink(
                        ev_store,
                        DemoScenario::build_catalog(),
                        worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        ctx_store,
                        ctx_log,
                    );
                    let started = recorder
                        .run(|| {
                            coord.start_session(
                                SessionId::const_new::<1>(),
                                workflow.clone(),
                                init_ctx.clone(),
                                GuardTag::const_new::<1>(),
                            )
                        })
                        .is_ok();
                    record_check(failure, started, "power_loss_start_session");
                    recorder.acknowledge(coord.view().event_log().accepted().len());
                    let art_ok = recorder.run(|| art_store.put(b"power-loss-artifact")).is_ok();
                    record_check(failure, art_ok, "power_loss_put_artifact");
                    for _ in 0..MAX_FS_TICKS {
                        match recorder.run(|| coord.tick()).ok() {
                            Some(TickOutcome::Completed(_)) => {
                                let snap_ok = recorder
                                    .run(|| persistence.save_contexts(coord.contexts()))
                                    .is_ok();
                                record_check(failure, snap_ok, "power_loss_save_contexts");
                                recorder.acknowledge(coord.view().event_log().accepted().len());
                                break;
                            }
                            Some(TickOutcome::Progressed(accepted)) => {
                                notify_retried_worker(coord.worker_mut(), accepted.payload());
                                let accepted_len = coord.view().event_log().accepted().len();
                                recorder.acknowledge(accepted_len);
                                if accepted_len == 4 {
                                    let snap_ok = recorder
                                        .run(|| persistence.save_contexts(coord.contexts()))
                                        .is_ok();
                                    record_check(failure, snap_ok, "power_loss_mid_save_contexts");
                                }
                            }
                            Some(
                                TickOutcome::Blocked(_)
                                | TickOutcome::ReportRefused { .. }
                                | TickOutcome::ReportDropped { .. }
                                | TickOutcome::Stuck(_)
                                | TickOutcome::Idle,
                            )
                            | None => {
                                let _ = coord.worker_mut().step_delivery();
                            }
                        }
                    }
                });
            });
            recorder.crashes().unwrap_or_default()
        },
    )
}

/// Execute the runtime `SessionPersistence` power-loss and `StorageFull`
/// (`ENOSPC`) DST track using `sync_probe` and [`crate::ports::SimTempIdPort`].
///
/// Records every durable file/directory sync across a `DemoScenario` run under
/// both `DirOrder::Posix` (even seeds) and `DirOrder::Journaled` (odd seeds),
/// verifies three `StorageFull` rollback/retry/reopen probes via
/// [`crate::oracle::verify_enospc_probe_outcome`], and recovers every sampled
/// post-power-loss disk image to the exact canonical exit context and replay
/// confluence.
///
/// # Errors
///
/// Returns [`SimError`] if any power-loss recovery drops an acknowledged fact,
/// refuses a legal post-crash disk, fails replay confluence, or fails an ENOSPC
/// rollback/retry oracle.
#[cfg(unix)]
pub fn run_power_loss_chaos_track(seed: u64) -> Result<PowerLossChaosReport, SimError> {
    use crate::power_loss::DirOrder;

    let mut failure = None;
    let dir_order = if seed.is_multiple_of(2) { DirOrder::Posix } else { DirOrder::Journaled };
    let expected_items: Vec<String> =
        EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let temp_opt = TempSessionDir::create_in(
        &std::env::temp_dir(),
        "power-loss",
        seed,
        &TEMP_DIR_SEQ,
        MAX_TEMP_DIR_ATTEMPTS,
    )
    .ok();
    record_check(&mut failure, temp_opt.is_some(), "power_loss_temp_dir");
    let (recovered_count, enospc_verified, confluence_total) = temp_opt.map_or((0, 0, 0), |temp| {
        let enospc_verified = probe_enospc_storage_full_on_persistence(temp.path(), &mut failure);
        let crashes = record_live_power_loss_crashes(
            &temp.path().join("live"),
            dir_order,
            seed,
            &mut failure,
        );
        record_check(&mut failure, !crashes.is_empty(), "power_loss_crashes_sampled");
        let mut confluence_total = 0usize;
        for (idx, crash) in crashes.iter().enumerate() {
            let crash_dir = temp.path().join(format!("crash-{idx}"));
            confluence_total += recover_and_finish_power_crash(
                crash,
                &crash_dir,
                seed.wrapping_add(u64::try_from(idx).unwrap_or(0)),
                &expected_items,
                &mut failure,
            );
        }
        (crashes.len(), enospc_verified, confluence_total)
    });

    finish_oracle(failure).map(|()| PowerLossChaosReport {
        seed: SimSeed(seed),
        dir_order,
        crash_images_recovered: recovered_count,
        enospc_probes_verified: enospc_verified,
        confluence_trials_passed: confluence_total,
    })
}

#[cfg(test)]
#[path = "../tests/unit/file_store_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/file_store_chaos.rs"]
mod proptests;
