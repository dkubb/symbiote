//! Typed operational error shared across `symbiote-babl-runner` orchestration modules.

use core::sync::atomic::{AtomicBool, Ordering};

/// Typed operational error returned by `symbiote-babl-runner` runners.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunnerError {
    /// Configuration, manifest, revision, or signal log input failed validation.
    #[error("invalid {field}: {detail}")]
    InvalidConfig {
        /// Name of the invalid configuration field or input artifact.
        field: &'static str,
        /// Explanatory validation failure detail.
        detail: String,
    },
    /// Filesystem, subprocess, or persistence I/O operation failed.
    #[error("I/O error during {operation}: {detail}")]
    Io {
        /// Operation that failed.
        operation: &'static str,
        /// Explanatory error detail.
        detail: String,
    },
    /// Scratch directory is already exclusively locked by another active watcher.
    #[error(
        "scratch directory `{scratch_dir}` is already locked by another active sym watch process"
    )]
    ScratchDirLocked {
        /// Path to the contended scratch directory.
        scratch_dir: String,
    },
    /// Signal log file is already exclusively locked by another active writer.
    #[error("signal log `{signal_log}` is already locked by another active writer")]
    SignalLogLocked {
        /// Path to the contended signal log file.
        signal_log: String,
    },
    /// Cooperative operator signal (`SIGINT` or `SIGTERM`) interrupted the command.
    #[error("command interrupted by operator signal")]
    Interrupted,
}

pub(crate) fn check_optional_interrupt(interrupt: Option<&AtomicBool>) -> Result<(), RunnerError> {
    if interrupt.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(RunnerError::Interrupted);
    }
    Ok(())
}
