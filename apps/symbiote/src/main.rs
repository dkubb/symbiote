//! Thin composition root binary (`sym`) for the Symbiote Petri-net agentic harness.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    symbiote::run_main()
}
