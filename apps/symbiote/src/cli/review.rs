//! Command-line arguments, value parsers, and builder for `sym review`.

use clap::{ArgAction, Args};
use symbiote_babl::WorkStratum;
use symbiote_babl_runner::{
    OutputFormat, PackManifestPath, PreferencesPath, ReviewOptions, RevisionRange,
    SignalLogPath as ReviewSignalLogPath,
};

#[derive(Args, Debug)]
pub(super) struct ClapReviewArgs {
    /// Path to a babl-f.pack.yaml manifest or pack directory.
    #[arg(long, required = true, value_parser = parse_pack_manifest_path_value)]
    pub(super) pack: PackManifestPath,
    /// Pinned two-dot Git revision range (BASE..HEAD).
    #[arg(long, required = true, value_parser = parse_revision_range_value)]
    pub(super) rev: RevisionRange,
    /// Active `WorkStratum` to load and review (L1, L2, L3, L4).
    #[arg(long, required = true, value_parser = parse_work_stratum_value)]
    pub(super) stratum: WorkStratum,
    /// Optional append-only babl-f JSONL signal log output path.
    #[arg(long = "output-log", value_parser = parse_review_signal_log_path_value)]
    pub(super) output_log: Option<ReviewSignalLogPath>,
    /// Optional local engineering preferences Markdown file path.
    #[arg(long, value_parser = parse_preferences_path_value)]
    pub(super) preferences: Option<PreferencesPath>,
    /// Emit pretty-printed JSON output.
    #[arg(long, action = ArgAction::SetTrue)]
    pub(super) json: bool,
}

fn parse_pack_manifest_path_value(raw: &str) -> Result<PackManifestPath, String> {
    PackManifestPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

fn parse_revision_range_value(raw: &str) -> Result<RevisionRange, String> {
    RevisionRange::parse(raw).map_err(|err| err.to_string())
}

pub(super) fn parse_work_stratum_value(raw: &str) -> Result<WorkStratum, String> {
    WorkStratum::parse(raw).map_err(|_| "expected one of: L1, L2, L3, L4".to_owned())
}

pub(super) fn parse_review_signal_log_path_value(raw: &str) -> Result<ReviewSignalLogPath, String> {
    ReviewSignalLogPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

pub(super) fn parse_preferences_path_value(raw: &str) -> Result<PreferencesPath, String> {
    PreferencesPath::try_new(raw.to_owned()).map_err(|err| err.to_string())
}

pub(super) fn build_review_options(args: ClapReviewArgs) -> ReviewOptions {
    ReviewOptions {
        pack: args.pack,
        rev: args.rev,
        stratum: args.stratum,
        output_log: args.output_log,
        preferences: args.preferences,
        format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
    }
}
