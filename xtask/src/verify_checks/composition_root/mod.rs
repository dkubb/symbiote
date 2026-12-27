//! Composition-root isolation and exhaustive concrete-port classification ratchet.

mod catalog;
mod scanner;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[cfg(test)]
pub(in crate::verify_checks) use catalog::AssocCallKind;
use catalog::ConcretePortInfo;
pub(in crate::verify_checks) use catalog::{
    build_concrete_port_catalog, verify_concrete_port_definition_exists,
};
use scanner::{ObservedPortImpl, scan_file_for_concrete_ports};

use super::cfg_resolver::CfgExpr;
use super::port_parity::{
    PUBLIC_TRAIT_MANIFEST, PublicTraitManifestEntry, build_port_trait_catalog,
};
use super::workspace::{collect_crate_entry_files, discover_package_dirs, target_crate_ident};

/// Closed-manifest entry naming one concrete real-world port implementation
/// (or real-world persistence facade) whose direct construction must remain
/// confined to its defining file and explicit composition roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::verify_checks) struct ConcreteRealWorldPort {
    pub(in crate::verify_checks) crate_name: &'static str,
    pub(in crate::verify_checks) type_name: &'static str,
    pub(in crate::verify_checks) defining_file: &'static str,
    /// [`PublicTraitKind::Port`](crate::domain::PublicTraitKind::Port) traits
    /// implemented by this concrete type in non-sim workspace code (empty only
    /// for real-world persistence facades wrapping concrete ports).
    pub(in crate::verify_checks) implemented_ports: &'static [&'static str],
}

/// Explicit per-file allowlist entry permitting direct construction of named
/// concrete real-world port implementations outside their defining file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::verify_checks) struct CompositionRootAllowance {
    pub(in crate::verify_checks) rel_file: &'static str,
    pub(in crate::verify_checks) allowed_ports: &'static [&'static str],
}

/// Explicit, provenance-tracked exemption for a non-sim concrete type that
/// implements a [`PublicTraitKind::Port`](crate::domain::PublicTraitKind::Port)
/// trait without performing direct real-world I/O.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::verify_checks) struct ExemptPortImplementation {
    pub(in crate::verify_checks) crate_name: &'static str,
    pub(in crate::verify_checks) type_name: &'static str,
    pub(in crate::verify_checks) port_trait: &'static str,
    pub(in crate::verify_checks) rationale: &'static str,
}

/// Closed list of concrete real-world port implementations across the workspace.
pub(in crate::verify_checks) const CONCRETE_REAL_WORLD_PORTS: &[ConcreteRealWorldPort] = &[
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsCgroupV2Fs",
        defining_file: "crates/symbiote-adapter-cli/src/cgroup.rs",
        implemented_ports: &["CgroupV2Fs"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsManagedChild",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
        implemented_ports: &["ManagedChildPort"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsProcessControl",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
        implemented_ports: &["ProcessControlPort"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "StdProcessRunner",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
        implemented_ports: &["ProcessRunner", "ProcessSpawner"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "StdSpawnedProcess",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
        implemented_ports: &["SpawnedProcess"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "ThreadedProcessHandle",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
        implemented_ports: &["SpawnedProcess"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "ThreadedProcessSpawner",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
        implemented_ports: &["ProcessSpawner"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "CurlHttpTransport",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
        implemented_ports: &["HttpTransport", "HttpTransportSpawner"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "CurlSpawnedRequest",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
        implemented_ports: &["SpawnedHttpRequest"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "ThreadedHttpHandle",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
        implemented_ports: &["SpawnedHttpRequest"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "ThreadedHttpTransportSpawner",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
        implemented_ports: &["HttpTransportSpawner"],
    },
    // Concrete filesystem persistence facade coupling `FileContextLog` and `ContextStore`.
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "DurableContextStore",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
        implemented_ports: &[],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        implemented_ports: &["ArtifactStore"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileContextLog",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
        implemented_ports: &["ContextStoreSink"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileEventLogStore",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
        implemented_ports: &["EventLogStore"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileSignalLogStore",
        defining_file: "crates/symbiote-runtime/src/babl_signal.rs",
        implemented_ports: &["SignalLogStore"],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "OsTempIdPort",
        defining_file: "crates/symbiote-runtime/src/temp_id.rs",
        implemented_ports: &["TempIdPort"],
    },
    // Concrete filesystem persistence facade opening durable session stores.
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "SessionPersistence",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
        implemented_ports: &[],
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "SystemClock",
        defining_file: "crates/symbiote-runtime/src/clock.rs",
        implemented_ports: &["ClockPort"],
    },
];

/// Explicit, provenance-annotated table of non-sim concrete `impl <Port> for <Type>`
/// implementations that are intentionally exempt from composition-root confinement
/// (in-memory stores, deterministic clocks/envs, pure stateless rankers, forwarding
/// wrappers, and injectable generic adapters).
///
/// `origin_task`: `T-VERIFY-COMPOSITION-ROOT-AND-COVERAGE-FLOOR`.
/// `enforcement_owner`: `xtask verify (check_composition_root_isolation) (active)`.
/// `Revisit when:` compiler-enforced port markers or sealed capability tokens
/// distinguish pure/in-memory port implementations from real-world I/O ports
/// without a manual classification table.
/// Any unclassified non-sim `impl <Port> for <Type>` fails `cargo xtask verify`,
/// and any stale exemption whose `impl` no longer exists fails until pruned.
pub(in crate::verify_checks) const EXEMPT_PORT_IMPLEMENTATIONS: &[ExemptPortImplementation] = &[
    ExemptPortImplementation {
        crate_name: "symbiote",
        type_name: "DynProcessRunner",
        port_trait: "ProcessRunner",
        rationale: "dynamic dispatch forwarding wrapper over an already-injected `&dyn ProcessRunner`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote",
        type_name: "PinnedWorktreeSpawner",
        port_trait: "ProcessSpawner",
        rationale: "forwarding wrapper injecting pinned worktree cwd into an inner `ProcessSpawner`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote",
        type_name: "PlanGateWorkerPort",
        port_trait: "WorkerPort",
        rationale: "generic injectable worker decorator routing external gate transitions through an injected `ProcessSpawner` and `ClockPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote",
        type_name: "ReadyProcessHandle",
        port_trait: "SpawnedProcess",
        rationale: "in-memory handle wrapping an already-completed synchronous `ProcessOutput`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote",
        type_name: "ReconcileWorker",
        port_trait: "WorkerPort",
        rationale: "non-spawning reconcile-only worker adapter that refuses live job execution",
    },
    ExemptPortImplementation {
        crate_name: "symbiote",
        type_name: "SharedSpawner",
        port_trait: "ProcessSpawner",
        rationale: "single-threaded forwarding wrapper sharing one injected `ProcessSpawner` across CLI and gate execution",
    },
    ExemptPortImplementation {
        crate_name: "symbiote",
        type_name: "SyncRunnerSpawner",
        port_trait: "ProcessSpawner",
        rationale: "synchronous forwarding adapter over an injected `ProcessRunner`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-cli",
        type_name: "BoxedSpawnedProcess",
        port_trait: "SpawnedProcess",
        rationale: "type-erased forwarding wrapper around `Box<dyn SpawnedProcess>`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-cli",
        type_name: "CliWorkerPort",
        port_trait: "WorkerPort",
        rationale: "generic injectable worker adapter parameterized over `ProcessRunner` and `ClockPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-cli",
        type_name: "ConcurrentCliWorkerPort",
        port_trait: "WorkerPort",
        rationale: "generic injectable concurrent worker adapter parameterized over `ProcessSpawner` and `ClockPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-cli",
        type_name: "FakeProcessRunner",
        port_trait: "ProcessRunner",
        rationale: "deterministic in-memory fake `ProcessRunner` with no OS process spawning",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-cli",
        type_name: "SharedProcessRunner",
        port_trait: "ProcessRunner",
        rationale: "synchronized forwarding wrapper delegating to an inner `ProcessRunner`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-llm",
        type_name: "BoxedSpawnedHttpRequest",
        port_trait: "SpawnedHttpRequest",
        rationale: "type-erased forwarding wrapper around `Box<dyn SpawnedHttpRequest>`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-llm",
        type_name: "ConcurrentOpenResponsesWorkerPort",
        port_trait: "WorkerPort",
        rationale: "generic injectable concurrent LLM worker adapter parameterized over `HttpTransportSpawner` and `ClockPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-llm",
        type_name: "FakeHttpTransport",
        port_trait: "HttpTransport",
        rationale: "deterministic in-memory fake `HttpTransport` with no network I/O",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-llm",
        type_name: "OpenResponsesWorkerPort",
        port_trait: "WorkerPort",
        rationale: "generic injectable LLM worker adapter parameterized over `HttpTransport` and `ClockPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-adapter-llm",
        type_name: "SharedHttpTransport",
        port_trait: "HttpTransport",
        rationale: "synchronized forwarding wrapper delegating to an inner `HttpTransport`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "Arc",
        port_trait: "ClockPort",
        rationale: "blanket `Arc<C>` forwarding implementation delegating to an inner `ClockPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "Arc",
        port_trait: "DrainWaitPort",
        rationale: "blanket `Arc<W>` forwarding implementation delegating to an inner `DrainWaitPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "Arc",
        port_trait: "TempIdPort",
        rationale: "blanket `Arc<T>` forwarding implementation delegating to an inner `TempIdPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "ClockDrainWait",
        port_trait: "DrainWaitPort",
        rationale: "generic forwarding adapter delegating drain waits to an injected `ClockPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "DeterministicEnv",
        port_trait: "RuntimeEnv",
        rationale: "pure deterministic in-memory `RuntimeEnv` implementation",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "EventLogSoftLimitObserver",
        port_trait: "SoftLimitObserver",
        rationale: "injectable `SoftLimitObserver` delegating persistence to an injected `SignalLogStore` with no direct filesystem I/O",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "InMemoryArtifactStore",
        port_trait: "ArtifactStore",
        rationale: "deterministic in-memory `ArtifactStore` implementation with no filesystem I/O",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "InMemoryEventLogStore",
        port_trait: "EventLogStore",
        rationale: "deterministic in-memory `EventLogStore` implementation with no filesystem I/O",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "InMemorySignalLogStore",
        port_trait: "SignalLogStore",
        rationale: "deterministic in-memory `SignalLogStore` implementation with no filesystem I/O",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "ManualClock",
        port_trait: "ClockPort",
        rationale: "deterministic manually-stepped `ClockPort` implementation with no system clock access",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "ManualDrainWait",
        port_trait: "DrainWaitPort",
        rationale: "deterministic virtual-time `DrainWaitPort` backed by `ManualClock` with zero OS sleeps",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "ManualTempIdPort",
        port_trait: "TempIdPort",
        rationale: "deterministic in-memory `TempIdPort` implementation with no OS PID, environment, or entropy reads",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "NoopContextSink",
        port_trait: "ContextStoreSink",
        rationale: "stateless no-op `ContextStoreSink` implementation",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "NoopSoftLimitObserver",
        port_trait: "SoftLimitObserver",
        rationale: "pure no-op `SoftLimitObserver` performing no I/O",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "OrderedWorkerPort",
        port_trait: "WorkerPort",
        rationale: "deterministic forwarding wrapper enforcing ordered dispatch over an inner `WorkerPort`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "RecordingSoftLimitObserver",
        port_trait: "SoftLimitObserver",
        rationale: "pure bounded in-memory `SoftLimitObserver` performing no I/O",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-scheduler",
        type_name: "CapabilityPriorityRanker",
        port_trait: "Ranker",
        rationale: "pure stateless capability-priority `Ranker`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-scheduler",
        type_name: "CausalFifoRanker",
        port_trait: "Ranker",
        rationale: "pure stateless causal-FIFO `Ranker`",
    },
    ExemptPortImplementation {
        crate_name: "symbiote-scheduler",
        type_name: "SessionPriorityRanker",
        port_trait: "Ranker",
        rationale: "pure stateless session-priority `Ranker`",
    },
];

/// Explicit, shrinking-ratchet allowlist of non-defining files permitted to
/// directly construct specific concrete real-world port implementations.
///
/// `origin_task`: `T-VERIFY-PORT-PARITY` (updated in `T-SEAM-CLOCK-AND-PROCESS-CONTROL`
/// and `T-VERIFY-COMPOSITION-ROOT-AND-COVERAGE-FLOOR`).
/// `Revisit when:` convenience constructors (`StdProcessRunner::new`,
/// `CliWorkerPort::new`, `OpenResponsesWorkerPort::new`) are removed or sealed
/// behind composition-root capability tokens.
/// Any non-allowlisted construction fails `cargo xtask verify`, and any stale
/// allowance whose file stops constructing that concrete port fails until pruned.
pub(in crate::verify_checks) const COMPOSITION_ROOT_ALLOWLIST: &[CompositionRootAllowance] = &[
    // Top-level CLI composition root wiring production clock, temp-ID port, process runner, and curl transport.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/lib.rs",
        allowed_ports: &["CurlHttpTransport", "OsTempIdPort", "StdProcessRunner", "SystemClock"],
    },
    // CLI `run-plan` composition-root boundary opening durable on-disk session persistence.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/plan_runner.rs",
        allowed_ports: &["SessionPersistence"],
    },
    // CLI `reconcile` composition-root boundary opening durable on-disk session persistence.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/reconcile.rs",
        allowed_ports: &["SessionPersistence"],
    },
    // CLI `status` composition-root boundary opening read-only durable session persistence.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/status.rs",
        allowed_ports: &["SessionPersistence"],
    },
    // CLI operational telemetry composition-root boundary persisting `babl-f` JSONL signals.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/telemetry.rs",
        allowed_ports: &["FileSignalLogStore"],
    },
    // Linux cgroup leaf preparation convenience helper defaulting to `OsTempIdPort`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-cli/src/cgroup.rs",
        allowed_ports: &["OsTempIdPort"],
    },
    // `StdProcessRunner::new` / `ThreadedProcessSpawner::new` default-clock convenience constructors.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-cli/src/runner.rs",
        allowed_ports: &["SystemClock"],
    },
    // `SharedProcessRunner::new` default-clock convenience constructor (`with_clock` is injected).
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-cli/src/runner/wrappers.rs",
        allowed_ports: &["SystemClock"],
    },
    // `CliWorkerPort::new` / `ConcurrentCliWorkerPort::{new,from_runner}` convenience constructors.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-cli/src/worker.rs",
        allowed_ports: &["OsTempIdPort", "SystemClock", "ThreadedProcessSpawner"],
    },
    // `SharedHttpTransport::new`, `CurlHttpTransport::new`, `ThreadedHttpTransportSpawner::new`,
    // and orphan HTTP reaper default-clock convenience constructors.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-llm/src/transport.rs",
        allowed_ports: &["SystemClock"],
    },
    // `OpenResponsesWorkerPort::new` / `ConcurrentOpenResponsesWorkerPort::{new,from_transport}`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-llm/src/worker.rs",
        allowed_ports: &["SystemClock", "ThreadedHttpTransportSpawner"],
    },
    // `SessionPersistence::open*` / `FileEventLogStore::open` / `FileContextLog::open` default
    // convenience constructors (`*_with_temp_id` is injected).
    CompositionRootAllowance {
        rel_file: "crates/symbiote-runtime/src/file_store.rs",
        allowed_ports: &["FileArtifactStore", "OsTempIdPort"],
    },
    // `FileArtifactStore::open*` default temp-ID convenience constructors (`open_with_temp_id` is injected).
    CompositionRootAllowance {
        rel_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        allowed_ports: &["OsTempIdPort"],
    },
    // `save_context_store` default temp-ID convenience helper (`save_context_store_with_temp_id` is injected).
    CompositionRootAllowance {
        rel_file: "crates/symbiote-runtime/src/file_store/snapshot.rs",
        allowed_ports: &["OsTempIdPort"],
    },
    // Dedicated `symbiote-babl` soft-limit and telemetry observation simulator harness.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-sim/src/babl_telemetry.rs",
        allowed_ports: &["FileSignalLogStore"],
    },
    // Dedicated real-adapter lifecycle and threaded-spawner parity harness in `symbiote-sim`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-sim/src/concurrent_adapter_chaos.rs",
        allowed_ports: &[
            "CurlHttpTransport",
            "StdProcessRunner",
            "SystemClock",
            "ThreadedHttpTransportSpawner",
            "ThreadedProcessSpawner",
        ],
    },
    // Dedicated on-disk durability and crash-recovery parity harness in `symbiote-sim`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-sim/src/file_store_chaos.rs",
        allowed_ports: &["FileContextLog", "FileEventLogStore", "SessionPersistence"],
    },
    // Dedicated `ProcessControlPort` fault-injection harness driving `StdProcessRunner` with `SimProcessControlPort`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-sim/src/process_control_chaos.rs",
        allowed_ports: &["StdProcessRunner"],
    },
];

/// Enforce composition-root isolation and exhaustive non-sim concrete-port
/// classification across `crates/` and `apps/`.
pub(crate) fn check_composition_root_isolation(repo_root: &Path) -> Result<(), String> {
    check_composition_root_isolation_with_classification(
        repo_root,
        CONCRETE_REAL_WORLD_PORTS,
        COMPOSITION_ROOT_ALLOWLIST,
        PUBLIC_TRAIT_MANIFEST,
        EXEMPT_PORT_IMPLEMENTATIONS,
    )
}

#[cfg(test)]
pub(in crate::verify_checks) fn check_composition_root_isolation_with(
    repo_root: &Path,
    concrete_ports: &[ConcreteRealWorldPort],
    allowlist: &[CompositionRootAllowance],
) -> Result<(), String> {
    check_composition_root_isolation_with_classification(
        repo_root,
        concrete_ports,
        allowlist,
        &[],
        &[],
    )
}

fn validate_exempt_port_implementations(
    exempt_impls: &[ExemptPortImplementation],
    known_port_traits: &BTreeSet<&str>,
    concrete_crate_types: &BTreeSet<(&str, &str)>,
) -> Result<BTreeSet<(&'static str, &'static str, &'static str)>, String> {
    let mut exempt_port_impls: BTreeSet<(&'static str, &'static str, &'static str)> =
        BTreeSet::new();
    for entry in exempt_impls {
        if entry.rationale.trim().is_empty() {
            return Err(format!(
                "`EXEMPT_PORT_IMPLEMENTATIONS` entry `{}::{} as {}` has an empty rationale",
                entry.crate_name, entry.type_name, entry.port_trait
            ));
        }
        if !known_port_traits.is_empty() && !known_port_traits.contains(entry.port_trait) {
            return Err(format!(
                "`EXEMPT_PORT_IMPLEMENTATIONS` entry `{}::{}` references unknown port trait `{}`",
                entry.crate_name, entry.type_name, entry.port_trait
            ));
        }
        if concrete_crate_types.contains(&(entry.crate_name, entry.type_name)) {
            return Err(format!(
                "conflicting port classification: `{}::{}` appears in both `CONCRETE_REAL_WORLD_PORTS` and `EXEMPT_PORT_IMPLEMENTATIONS`",
                entry.crate_name, entry.type_name
            ));
        }
        if !exempt_port_impls.insert((entry.crate_name, entry.type_name, entry.port_trait)) {
            return Err(format!(
                "duplicate `EXEMPT_PORT_IMPLEMENTATIONS` entry `{}::{} as {}`",
                entry.crate_name, entry.type_name, entry.port_trait
            ));
        }
    }
    Ok(exempt_port_impls)
}

fn build_allowed_pairs(
    allowlist: &[CompositionRootAllowance],
    known_type_names: &BTreeSet<&str>,
) -> Result<BTreeSet<(&'static str, &'static str)>, String> {
    let mut allowed_pairs: BTreeSet<(&'static str, &'static str)> = BTreeSet::new();
    for entry in allowlist {
        for &port_name in entry.allowed_ports {
            if !known_type_names.contains(port_name) {
                return Err(format!(
                    "`COMPOSITION_ROOT_ALLOWLIST` for `{}` references unknown concrete port `{port_name}`",
                    entry.rel_file
                ));
            }
            if !allowed_pairs.insert((entry.rel_file, port_name)) {
                return Err(format!(
                    "duplicate `COMPOSITION_ROOT_ALLOWLIST` entry `({:?}, {:?})`",
                    entry.rel_file, port_name
                ));
            }
        }
    }
    Ok(allowed_pairs)
}

pub(in crate::verify_checks) fn check_composition_root_isolation_with_classification(
    repo_root: &Path,
    concrete_ports: &[ConcreteRealWorldPort],
    allowlist: &[CompositionRootAllowance],
    port_manifest: &[PublicTraitManifestEntry],
    exempt_impls: &[ExemptPortImplementation],
) -> Result<(), String> {
    let known_port_traits: BTreeSet<&str> = port_manifest
        .iter()
        .filter(|entry| entry.kind.requires_sim_impl())
        .map(|entry| entry.trait_name)
        .collect();

    let mut port_by_key: BTreeMap<(String, String), ConcretePortInfo> = BTreeMap::new();
    let mut known_type_names: BTreeSet<&str> = BTreeSet::new();
    let mut concrete_crate_types: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut concrete_port_impls: BTreeSet<(&str, &str, &str)> = BTreeSet::new();
    let mut ports_by_crate_name: BTreeMap<&str, Vec<ConcreteRealWorldPort>> = BTreeMap::new();
    for &entry in concrete_ports {
        let key = (entry.crate_name.replace('-', "_"), entry.type_name.to_owned());
        if port_by_key.contains_key(&key) {
            return Err(format!(
                "duplicate `CONCRETE_REAL_WORLD_PORTS` entry `{}::{}`",
                entry.crate_name, entry.type_name
            ));
        }
        let info = verify_concrete_port_definition_exists(repo_root, entry)?;
        port_by_key.insert(key, info);
        known_type_names.insert(entry.type_name);
        concrete_crate_types.insert((entry.crate_name, entry.type_name));
        ports_by_crate_name.entry(entry.crate_name).or_default().push(entry);
        if !known_port_traits.is_empty() {
            for &port_trait in entry.implemented_ports {
                if !known_port_traits.contains(port_trait) {
                    return Err(format!(
                        "`CONCRETE_REAL_WORLD_PORTS` entry `{}::{}` references unknown port trait `{port_trait}`",
                        entry.crate_name, entry.type_name
                    ));
                }
                if !concrete_port_impls.insert((entry.crate_name, entry.type_name, port_trait)) {
                    return Err(format!(
                        "duplicate `implemented_ports` entry `{port_trait}` on `CONCRETE_REAL_WORLD_PORTS` entry `{}::{}`",
                        entry.crate_name, entry.type_name
                    ));
                }
            }
        }
    }

    let exempt_port_impls = validate_exempt_port_implementations(
        exempt_impls,
        &known_port_traits,
        &concrete_crate_types,
    )?;
    let allowed_pairs = build_allowed_pairs(allowlist, &known_type_names)?;

    let mut all_packages: Vec<(String, PathBuf)> = Vec::new();
    for root in ["crates", "apps"] {
        all_packages.extend(discover_package_dirs(&repo_root.join(root))?);
    }
    let catalog =
        build_concrete_port_catalog(repo_root, &all_packages, port_by_key, &ports_by_crate_name)?;
    let port_traits = build_port_trait_catalog(&all_packages, port_manifest)?;

    let mut observed_allowances: BTreeSet<(String, String)> = BTreeSet::new();
    let mut observed_port_impls: Vec<ObservedPortImpl> = Vec::new();
    for (pkg_name, pkg_dir) in &all_packages {
        let record_port_impls = !known_port_traits.is_empty() && pkg_name != "symbiote-sim";
        let mut active_stack = BTreeSet::new();
        for (target_idx, entry) in collect_crate_entry_files(pkg_dir)?.into_iter().enumerate() {
            let target_ident = target_crate_ident(pkg_name, target_idx, entry.kind);
            let rel_file = normalize_repo_rel_path(repo_root, &entry.path);
            scan_file_for_concrete_ports(
                repo_root,
                pkg_dir,
                pkg_name,
                &target_ident,
                &entry.path,
                &rel_file,
                &[],
                true,
                None,
                &CfgExpr::True,
                &catalog,
                &port_traits,
                record_port_impls,
                &allowed_pairs,
                &mut active_stack,
                &mut observed_allowances,
                &mut observed_port_impls,
            )?;
        }
    }

    for (rel_file, port_name) in &allowed_pairs {
        if !observed_allowances.contains(&((*rel_file).to_owned(), (*port_name).to_owned())) {
            return Err(format!(
                "stale `COMPOSITION_ROOT_ALLOWLIST` entry: `{rel_file}` no longer directly constructs `{port_name}`"
            ));
        }
    }

    if !known_port_traits.is_empty() {
        validate_port_impl_classification(
            &observed_port_impls,
            &concrete_port_impls,
            &exempt_port_impls,
        )?;
    }

    Ok(())
}

fn validate_port_impl_classification(
    observed_port_impls: &[ObservedPortImpl],
    concrete_port_impls: &BTreeSet<(&str, &str, &str)>,
    exempt_port_impls: &BTreeSet<(&str, &str, &str)>,
) -> Result<(), String> {
    let mut observed_keys: BTreeSet<(&str, &str, &str)> = BTreeSet::new();
    for obs in observed_port_impls {
        let key = (obs.crate_name.as_str(), obs.type_name.as_str(), obs.port_trait.as_str());
        observed_keys.insert(key);
        if !concrete_port_impls.contains(&key) && !exempt_port_impls.contains(&key) {
            return Err(format!(
                "unclassified concrete port implementation in `{}:{}`: `{}::{}` implements `{}`; classify it in `CONCRETE_REAL_WORLD_PORTS` or `EXEMPT_PORT_IMPLEMENTATIONS`",
                obs.rel_file, obs.line, obs.crate_name, obs.type_name, obs.port_trait
            ));
        }
    }

    for &(crate_name, type_name, port_trait) in concrete_port_impls {
        if !observed_keys.contains(&(crate_name, type_name, port_trait)) {
            return Err(format!(
                "stale `CONCRETE_REAL_WORLD_PORTS` entry: `{crate_name}::{type_name}` no longer has a non-sim `impl {port_trait}` in the workspace"
            ));
        }
    }

    for &(crate_name, type_name, port_trait) in exempt_port_impls {
        if !observed_keys.contains(&(crate_name, type_name, port_trait)) {
            return Err(format!(
                "stale `EXEMPT_PORT_IMPLEMENTATIONS` entry: `{crate_name}::{type_name}` no longer has a non-sim `impl {port_trait}` in the workspace"
            ));
        }
    }

    Ok(())
}

fn normalize_repo_rel_path(repo_root: &Path, file: &Path) -> String {
    file.strip_prefix(repo_root).unwrap_or(file).to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
#[path = "../../../tests/property/verify_checks/composition_root.rs"]
mod proptests;
