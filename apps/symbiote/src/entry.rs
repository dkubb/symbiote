//! Shared process entry point and pipe-safe output emission for `sym` and `symbiote`.

use std::io;
use std::process::ExitCode;

use crate::{AppError, run_cli_os_with_progress};

fn write_line_and_flush<W: io::Write>(writer: &mut W, text: &str) -> io::Result<()> {
    writeln!(writer, "{text}")?;
    writer.flush()
}

/// Emit a CLI execution result to `stdout`/`stderr` without panicking on closed pipes.
///
/// Exit policy:
/// - `Ok(output)` written and flushed cleanly returns `ExitCode::SUCCESS` (`0`).
/// - `Ok(output)` encountering `io::ErrorKind::BrokenPipe` returns `ExitCode::SUCCESS` (`0`)
///   quietly so piping output into truncating readers (such as `head`) never panics.
/// - `Ok(output)` encountering any other stdout I/O error reports a best-effort error line to
///   `stderr` and returns `ExitCode::FAILURE` (`1`).
/// - `Err(err)` reports a best-effort error line to `stderr` (ignoring `BrokenPipe` or other
///   stderr I/O errors) and returns `ExitCode::from(err.exit_code())` (`2` for CLI parse/usage
///   errors, `3` for resumable budget stops, `4` for stranded in-doubt sessions, `1` for all
///   other permanent failures).
pub(crate) fn emit_cli_result<Out: io::Write, ErrOut: io::Write>(
    result: Result<String, AppError>,
    stdout: &mut Out,
    stderr: &mut ErrOut,
) -> ExitCode {
    match result {
        Ok(output) => match write_line_and_flush(stdout, &output) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(err) => {
                drop(write_line_and_flush(
                    stderr,
                    &format!("error: failed to write stdout: {err}"),
                ));
                ExitCode::FAILURE
            }
        },
        Err(err) => {
            let code = ExitCode::from(err.cli_exit_code());
            drop(write_line_and_flush(stderr, &format!("error: {err}")));
            code
        }
    }
}

/// Execute the `sym` / `symbiote` CLI binary against process arguments and stdio.
pub fn run_main() -> ExitCode {
    let result = run_cli_os_with_progress(std::env::args_os().skip(1), |line| {
        let mut stderr = std::io::stderr().lock();
        drop(write_line_and_flush(&mut stderr, line));
    });
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    emit_cli_result(result, &mut stdout, &mut stderr)
}

#[cfg(test)]
#[path = "../tests/unit/entry.rs"]
mod tests;
