//! Thin composition root library for the Symbiote Petri-net agentic harness.
//!
//! Wires CLI argument validation, simulation commands, structured schema
//! export, and provider-backed `Coordinator` execution with zero domain logic
//! inside the application crate.

#![forbid(unsafe_code)]

mod cli;
mod format;
mod session;

pub use crate::cli::{
    AppCommand, CliCommand, CliParseError, DEFAULT_DST_SEEDS, DEFAULT_MAX_TICKS, DEFAULT_SEED,
    DemoOptions, DstOptions, GoalText, MaxTicks, ProviderChoice, RunOptions, SeedCount,
    parse_cli_args, usage_text,
};
pub use crate::format::{
    format_demo_report, format_dst_reports, format_provider_schema, format_session_summary,
};
pub use crate::session::{
    AppError, CAP_CODE, CAP_DRAFT, CAP_INTEGRATE, CAP_PLAN, CAP_REMEDIATE, CAP_TESTS, CAP_VERIFY,
    DEFAULT_SESSION_CAPACITY, PATTERN_FAN_OUT_IMPLEMENT, PATTERN_REMEDIATION, SessionSummary,
    build_cli_provider_config, build_starter_catalog, build_starter_workflow,
    execute_session_with_worker, resolve_openresponses_config, starter_catalog_ids,
};
