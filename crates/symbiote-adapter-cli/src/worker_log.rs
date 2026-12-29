//! Byte limits for the combined stdout and stderr of a Codex worker.

use std::io::Write;

/// Warn once at 20 MiB. On 2026-12-29 a worker logged 4.08 MB in 795 seconds,
/// about 18 MB in an hour at the same rate.
pub const EXPECTED_WORKER_LOG_BYTES: usize = 20_971_520;

/// Stop above 40 MiB, twice the expected size. Skipped command output counts too.
pub const MAX_WORKER_LOG_BYTES: usize = 41_943_040;

/// Check the next read against the combined limit before keeping any bytes.
pub(crate) fn accepts_chunk(before: usize, size: usize, mut warnings: impl Write) -> bool {
    if size > MAX_WORKER_LOG_BYTES - before {
        return false;
    }
    if before < EXPECTED_WORKER_LOG_BYTES && before + size >= EXPECTED_WORKER_LOG_BYTES {
        let _warning = writeln!(
            warnings,
            "warning: Codex worker log reached {EXPECTED_WORKER_LOG_BYTES} bytes (limit {MAX_WORKER_LOG_BYTES} bytes)"
        );
    }
    true
}

#[cfg(test)]
#[path = "../tests/common/worker_log.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "../tests/unit/worker_log.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/worker_log.rs"]
mod proptests;
