//! Thin composition root binary for the Symbiote Petri-net agentic harness.

#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    match symbiote::run_cli(std::env::args().skip(1)) {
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
