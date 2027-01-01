//! Shared process entry point and pipe-safe output emission for `sym` and `symbiote`.

use core::sync::atomic::{AtomicBool, Ordering};
use std::ffi::OsString;
use std::io;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

use crate::{
    AppError, OutputFormat, format_cli_error, requested_output_format_os,
    run_cli_os_with_progress_and_interrupt,
};

static PROCESS_INTERRUPT_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

fn install_process_interrupt_handler() -> Arc<AtomicBool> {
    Arc::clone(PROCESS_INTERRUPT_FLAG.get_or_init(|| {
        let flag = Arc::new(AtomicBool::new(false));
        let signal_flag = Arc::clone(&flag);
        drop(ctrlc::set_handler(move || {
            signal_flag.store(true, Ordering::Release);
        }));
        flag
    }))
}

fn write_line_and_flush(writer: &mut dyn io::Write, text: &str) -> io::Result<()> {
    writeln!(writer, "{text}")?;
    writer.flush()
}

/// Emit a CLI execution result to `stdout`/`stderr` without panicking on closed pipes.
///
/// Exit policy:
/// - `Ok(output)` written and flushed cleanly returns `ExitCode::SUCCESS` (`0`).
/// - `Ok(output)` encountering `io::ErrorKind::BrokenPipe` returns `ExitCode::SUCCESS` (`0`)
///   quietly so piping output into truncating readers (such as `head`) never panics.
/// - `Ok(output)` encountering any other stdout I/O error reports a best-effort error to
///   `stderr` (plain text or versioned JSON matching `format`) and returns `ExitCode::FAILURE` (`1`).
/// - `Err(err)` reports a best-effort error to `stderr` (plain text or versioned JSON matching
///   `format`, ignoring `BrokenPipe` or other stderr I/O errors) and returns
///   `ExitCode::from(err.cli_exit_code())` (`2` for CLI parse/usage errors, `3` for resumable
///   budget stops, `4` for stranded in-doubt sessions, `130` for interruptions,
///   `1` for all other permanent failures).
pub(crate) fn emit_cli_result(
    result: Result<String, AppError>,
    format: OutputFormat,
    stdout: &mut dyn io::Write,
    stderr: &mut dyn io::Write,
) -> ExitCode {
    match result {
        Ok(output) => match write_line_and_flush(stdout, &output) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(err) => {
                let io_err = AppError::Io { operation: "write stdout", detail: err.to_string() };
                drop(write_line_and_flush(stderr, &format_cli_error(&io_err, format)));
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            let code = ExitCode::from(err.cli_exit_code());
            drop(write_line_and_flush(stderr, &format_cli_error(&err, format)));
            code
        }
    }
}

/// Execute the `sym` / `symbiote` CLI binary against process arguments and stdio.
///
/// Installs a safe process-wide `SIGINT`/`SIGTERM` handler wired to a
/// cooperative [`AtomicBool`] flag so `run-plan`, `watch`, `review`, and
/// `babl-f` stop new work on signal, terminate active child process groups
/// (while completing backtest scratch cleanup), and exit with status `130`
/// without requesting cancellation or changing saved admission state.
pub fn run_main() -> ExitCode {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let format = requested_output_format_os(raw_args.iter().cloned());
    let interrupt = install_process_interrupt_handler();
    let result = run_cli_os_with_progress_and_interrupt(raw_args, &interrupt, |line| {
        let mut stderr = std::io::stderr().lock();
        drop(write_line_and_flush(&mut stderr, line));
    });
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    emit_cli_result(result, format, &mut stdout, &mut stderr)
}

#[cfg(test)]
#[path = "../tests/unit/entry.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/entry.rs"]
mod proptests;
