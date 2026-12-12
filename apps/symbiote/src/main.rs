//! Thin composition root binary for the Symbiote Petri-net agentic harness.

#![forbid(unsafe_code)]

use std::io::Write as _;
use std::process::ExitCode;

fn main() -> ExitCode {
    let result = symbiote::run_cli_with_progress(std::env::args().skip(1), |line| {
        let mut stderr = std::io::stderr().lock();
        drop(writeln!(stderr, "{line}"));
        drop(stderr.flush());
    });
    match result {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
