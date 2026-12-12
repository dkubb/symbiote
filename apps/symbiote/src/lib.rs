//! Thin composition root library for the Symbiote Petri-net agentic harness.
//!
//! Wires CLI argument validation, simulation commands, structured schema
//! export, and provider-backed `Coordinator` execution with zero domain logic
//! inside the application crate.

#![forbid(unsafe_code)]

mod cli;

pub use crate::cli::{
    AppCommand, CliCommand, CliParseError, DEFAULT_DST_SEEDS, DEFAULT_MAX_TICKS, DEFAULT_SEED,
    DemoOptions, DstOptions, GoalText, MaxTicks, ProviderChoice, RunOptions, SeedCount,
    parse_cli_args, usage_text,
};
