//! Composition-root isolation ratchet for concrete real-world port implementations.

mod catalog;
mod scanner;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[cfg(test)]
pub(in crate::verify_checks) use catalog::AssocCallKind;
pub(in crate::verify_checks) use catalog::verify_concrete_port_definition_exists;
use catalog::{ConcretePortInfo, build_concrete_port_catalog};
use scanner::scan_file_for_concrete_ports;

use super::cfg_resolver::CfgExpr;
use super::workspace::{collect_crate_entry_files, discover_package_dirs};

/// Closed-manifest entry naming one concrete real-world port implementation
/// whose direct construction must remain confined to its defining file and
/// explicit composition roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::verify_checks) struct ConcreteRealWorldPort {
    pub(in crate::verify_checks) crate_name: &'static str,
    pub(in crate::verify_checks) type_name: &'static str,
    pub(in crate::verify_checks) defining_file: &'static str,
}

/// Explicit per-file allowlist entry permitting direct construction of named
/// concrete real-world port implementations outside their defining file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::verify_checks) struct CompositionRootAllowance {
    pub(in crate::verify_checks) rel_file: &'static str,
    pub(in crate::verify_checks) allowed_ports: &'static [&'static str],
}

/// Closed list of concrete real-world port implementations across the workspace.
pub(in crate::verify_checks) const CONCRETE_REAL_WORLD_PORTS: &[ConcreteRealWorldPort] = &[
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsCgroupV2Fs",
        defining_file: "crates/symbiote-adapter-cli/src/cgroup.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsManagedChild",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "OsProcessControl",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "StdProcessRunner",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "StdSpawnedProcess",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "ThreadedProcessHandle",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-cli",
        type_name: "ThreadedProcessSpawner",
        defining_file: "crates/symbiote-adapter-cli/src/runner.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "CurlHttpTransport",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "CurlSpawnedRequest",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "ThreadedHttpHandle",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-adapter-llm",
        type_name: "ThreadedHttpTransportSpawner",
        defining_file: "crates/symbiote-adapter-llm/src/transport.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "DurableContextStore",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileContextLog",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileEventLogStore",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "SessionPersistence",
        defining_file: "crates/symbiote-runtime/src/file_store.rs",
    },
    ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "SystemClock",
        defining_file: "crates/symbiote-runtime/src/clock.rs",
    },
];

/// Explicit, shrinking-ratchet allowlist of non-defining files permitted to
/// directly construct specific concrete real-world port implementations.
///
/// `origin_task`: `T-VERIFY-PORT-PARITY` (updated in `T-SEAM-CLOCK-AND-PROCESS-CONTROL`).
/// `Revisit when:` convenience constructors (`StdProcessRunner::new`,
/// `CliWorkerPort::new`, `OpenResponsesWorkerPort::new`) are removed or sealed
/// behind composition-root capability tokens.
/// Any non-allowlisted construction fails `cargo xtask verify`, and any stale
/// allowance whose file stops constructing that concrete port fails until pruned.
pub(in crate::verify_checks) const COMPOSITION_ROOT_ALLOWLIST: &[CompositionRootAllowance] = &[
    // Top-level CLI composition root wiring production clock, process runner, and curl transport.
    CompositionRootAllowance {
        rel_file: "apps/symbiote/src/lib.rs",
        allowed_ports: &["CurlHttpTransport", "StdProcessRunner", "SystemClock"],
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
    // `StdProcessRunner::new` default-clock convenience constructor (`with_clock` is injected).
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-cli/src/runner.rs",
        allowed_ports: &["SystemClock"],
    },
    // `CliWorkerPort::new` / `ConcurrentCliWorkerPort::{new,from_runner}` convenience constructors.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-cli/src/worker.rs",
        allowed_ports: &["SystemClock", "ThreadedProcessSpawner"],
    },
    // `OpenResponsesWorkerPort::new` / `ConcurrentOpenResponsesWorkerPort::{new,from_transport}`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-adapter-llm/src/worker.rs",
        allowed_ports: &["SystemClock", "ThreadedHttpTransportSpawner"],
    },
    // `SessionPersistence::open_artifact_store` / `open_readonly_artifact_store` facade methods.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-runtime/src/file_store.rs",
        allowed_ports: &["FileArtifactStore"],
    },
    // Dedicated real-adapter lifecycle and threaded-spawner parity harness in `symbiote-sim`.
    CompositionRootAllowance {
        rel_file: "crates/symbiote-sim/src/concurrent_adapter_chaos.rs",
        allowed_ports: &[
            "CurlHttpTransport",
            "StdProcessRunner",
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

/// Enforce composition-root isolation for concrete real-world port
/// implementations across `crates/` and `apps/`.
pub(crate) fn check_composition_root_isolation(repo_root: &Path) -> Result<(), String> {
    check_composition_root_isolation_with(
        repo_root,
        CONCRETE_REAL_WORLD_PORTS,
        COMPOSITION_ROOT_ALLOWLIST,
    )
}

pub(in crate::verify_checks) fn check_composition_root_isolation_with(
    repo_root: &Path,
    concrete_ports: &[ConcreteRealWorldPort],
    allowlist: &[CompositionRootAllowance],
) -> Result<(), String> {
    let mut port_by_key: BTreeMap<(String, String), ConcretePortInfo> = BTreeMap::new();
    let mut known_type_names: BTreeSet<&str> = BTreeSet::new();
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
        ports_by_crate_name.entry(entry.crate_name).or_default().push(entry);
    }

    let mut allowed_pairs: BTreeSet<(&str, &str)> = BTreeSet::new();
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

    let mut all_packages: Vec<(String, PathBuf)> = Vec::new();
    for root in ["crates", "apps"] {
        all_packages.extend(discover_package_dirs(&repo_root.join(root))?);
    }
    let catalog =
        build_concrete_port_catalog(repo_root, &all_packages, port_by_key, &ports_by_crate_name)?;

    let mut observed_allowances: BTreeSet<(String, String)> = BTreeSet::new();
    for (pkg_name, pkg_dir) in &all_packages {
        let crate_ident = pkg_name.replace('-', "_");
        let mut active_stack = BTreeSet::new();
        for entry in collect_crate_entry_files(pkg_dir)? {
            let rel_file = normalize_repo_rel_path(repo_root, &entry);
            scan_file_for_concrete_ports(
                repo_root,
                pkg_dir,
                &crate_ident,
                &entry,
                &rel_file,
                &[],
                true,
                None,
                &CfgExpr::True,
                &catalog,
                &allowed_pairs,
                &mut active_stack,
                &mut observed_allowances,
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

    Ok(())
}

fn normalize_repo_rel_path(repo_root: &Path, file: &Path) -> String {
    file.strip_prefix(repo_root).unwrap_or(file).to_string_lossy().replace('\\', "/")
}
