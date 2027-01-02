//! Verus-verified `verin` domain types, closed sets, and models for `xtask`.

use std::fmt;
use std::num::{NonZeroU8, NonZeroU16, NonZeroU32};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, use_type_invariant};

/// Closed four-axis LLVM-cov coverage metric taxonomy.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoverageAxis {
    /// Instrumented region coverage.
    #[verin(wire = "regions")]
    Regions,
    /// Instrumented function coverage.
    #[verin(wire = "functions")]
    Functions,
    /// Instrumented line coverage.
    #[verin(wire = "lines")]
    Lines,
    /// Instrumented branch coverage (nightly `--branch`).
    #[verin(wire = "branches")]
    Branches,
}

impl CoverageAxis {
    /// Return the capitalized display label used in summary tables.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Regions => "Regions",
            Self::Functions => "Functions",
            Self::Lines => "Lines",
            Self::Branches => "Branches",
        }
    }
}

/// Execution mode for `cargo xtask coverage`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoverageMode {
    /// Fail non-zero if any region, function, line, or branch is missed.
    #[verin(wire = "strict")]
    Strict,
    /// Fail non-zero if any axis exceeds its checked-in missed-count floor.
    #[verin(wire = "floor")]
    Floor,
    /// Print the coverage summary without failing on missed counts.
    #[verin(wire = "report-only")]
    ReportOnly,
}

/// Test-suite selection for `cargo xtask coverage`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoverageSuite {
    /// Run all unit, integration, and property tests with default random property seeds.
    #[verin(wire = "combined")]
    Combined,
    /// Run fixed unit and integration tests only, excluding all `mod proptests` tests.
    #[verin(wire = "fixed")]
    Fixed,
    /// Run `mod proptests` property tests only, with deterministic `PROPTEST_RNG_SEED=0`.
    #[verin(wire = "property")]
    Property,
}

impl CoverageSuite {
    /// Return the exact `cargo nextest -E` filter expression for workspaces or
    /// packages declaring external `[[test]] name = "property"` binaries, or
    /// `None` when running the combined test set.
    #[must_use]
    pub const fn nextest_filter_expr(self) -> Option<&'static str> {
        match self {
            Self::Combined => None,
            Self::Fixed => Some("not (binary(=property) | test(/(^|::)proptests::/))"),
            Self::Property => Some("binary(=property) | test(/(^|::)proptests::/)"),
        }
    }

    /// Return the legacy `cargo nextest -E` filter expression for targets that
    /// have no `[[test]] name = "property"` binary (avoiding nextest exit 94
    /// on an unmatched `binary(=property)` predicate), or `None` for combined.
    #[must_use]
    pub const fn legacy_nextest_filter_expr(self) -> Option<&'static str> {
        match self {
            Self::Combined => None,
            Self::Fixed => Some("not test(/(^|::)proptests::/)"),
            Self::Property => Some("test(/(^|::)proptests::/)"),
        }
    }

    /// Return the fixed `PROPTEST_RNG_SEED` override used strictly for
    /// deterministic property-suite coverage measurement, or `None` for suites
    /// that keep default random seeds or exclude property tests.
    #[must_use]
    pub const fn proptest_rng_seed(self) -> Option<&'static str> {
        match self {
            Self::Combined | Self::Fixed => None,
            Self::Property => Some("0"),
        }
    }
}

/// CLI test-suite selection for `cargo xtask coverage`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoverageSuiteSelection {
    /// Run all unit, integration, and property tests with default random property seeds.
    #[verin(wire = "combined")]
    Combined,
    /// Run fixed unit and integration tests only, excluding all `mod proptests` tests.
    #[verin(wire = "fixed")]
    Fixed,
    /// Run `mod proptests` property tests only, with deterministic `PROPTEST_RNG_SEED=0`.
    #[verin(wire = "property")]
    Property,
    /// Run fixed then property suites in sequence, reusing compiled instrumented artifacts.
    #[verin(wire = "both")]
    Both,
}

impl CoverageSuiteSelection {
    /// Return the ordered concrete [`CoverageSuite`] runs implied by this selection.
    #[must_use]
    pub const fn suites(self) -> &'static [CoverageSuite] {
        match self {
            Self::Combined => &[CoverageSuite::Combined],
            Self::Fixed => &[CoverageSuite::Fixed],
            Self::Property => &[CoverageSuite::Property],
            Self::Both => &[CoverageSuite::Fixed, CoverageSuite::Property],
        }
    }
}

/// Validated Rustup toolchain identifier for `cargo xtask coverage` (`1..=128` ASCII bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CoverageToolchain(String);

/// Coverage counts for one LLVM-cov metric axis with Verus-verified accounting
/// invariant `covered + notcovered == count`.
#[verin::model]
#[verin::check(
    InconsistentCounts,
    "coverage axis counts must satisfy covered + notcovered == count",
    exec = Self::check_counts,
    spec = Self::spec_counts
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxisCounts {
    /// Total instrumented items on this axis.
    count: u64,
    /// Covered items on this axis.
    covered: u64,
    /// Uncovered (missed) items on this axis (`count - covered`).
    notcovered: u64,
}

impl Default for AxisCounts {
    #[inline]
    fn default() -> Self {
        Self::zero()
    }
}

impl AxisCounts {
    /// Format the strict coverage percentage, flagging zero-count axes as vacuous.
    #[must_use]
    pub fn format_pct(self) -> String {
        if !self.is_non_vacuous() {
            return "0.00% (vacuous)".to_owned();
        }
        let bps = u128::from(self.covered)
            .saturating_mul(10_000)
            .checked_div(u128::from(self.count))
            .unwrap_or(0);
        let whole = bps / 100;
        let frac = bps % 100;
        format!("{whole}.{frac:02}%")
    }

    /// Format the DST-only coverage percentage (`100.00%` when zero items exist).
    #[must_use]
    pub fn format_dst_pct(self) -> String {
        if !self.is_non_vacuous() {
            return "100.00%".to_owned();
        }
        let bps = u128::from(self.covered)
            .saturating_mul(10_000)
            .checked_div(u128::from(self.count))
            .unwrap_or(0);
        let whole = bps / 100;
        let frac = bps % 100;
        format!("{whole}.{frac:02}%")
    }
}

/// Four-axis workspace totals parsed from `cargo llvm-cov --branch --json --summary-only`.
#[verin::model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageTotals {
    /// Region coverage totals.
    regions: AxisCounts,
    /// Function coverage totals.
    functions: AxisCounts,
    /// Line coverage totals.
    lines: AxisCounts,
    /// Branch coverage totals measured via nightly `--branch` instrumentation.
    branches: AxisCounts,
}

impl Default for CoverageTotals {
    #[inline]
    fn default() -> Self {
        Self::zero()
    }
}

/// Four-axis coverage regression floor specifying the maximum allowed missed
/// count on each LLVM-cov metric axis for `cargo xtask coverage --floor`.
#[verin::model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageFloor {
    /// Maximum allowed missed regions.
    max_missed_regions: u64,
    /// Maximum allowed missed functions.
    max_missed_functions: u64,
    /// Maximum allowed missed lines.
    max_missed_lines: u64,
    /// Maximum allowed missed branches.
    max_missed_branches: u64,
}

/// Four-axis maximum allowed slack below a [`CoverageFloor`] before
/// `cargo xtask coverage --floor` fails and requires ratcheting the floor down.
#[verin::model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageSlackCap {
    /// Maximum allowed missed-region slack below the floor limit.
    max_regions_slack: u64,
    /// Maximum allowed missed-function slack below the floor limit.
    max_functions_slack: u64,
    /// Maximum allowed missed-line slack below the floor limit.
    max_lines_slack: u64,
    /// Maximum allowed missed-branch slack below the floor limit.
    max_branches_slack: u64,
}

/// Bounded architectural crate tier declared in `[package.metadata.symbiote] tier = 0..=5`.
#[verin::domain(0..=5)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CrateTier(u8);

impl CrateTier {
    /// Maximum valid architectural crate tier (`5`).
    pub const MAX: Self = Self::const_new::<5>();
}

/// Closed classification of a directed dependency edge between two [`CrateTier`]s.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TierDependencyKind {
    /// Strictly downward dependency (`dep.tier < pkg.tier` with `pkg.tier > 0`).
    #[verin(wire = "downward")]
    Downward,
    /// Same-tier lateral dependency (`dep.tier == pkg.tier` with `pkg.tier > 0`).
    #[verin(wire = "lateral")]
    Lateral,
    /// Forbidden upward dependency (`dep.tier > pkg.tier` with `pkg.tier > 0`).
    #[verin(wire = "upward")]
    Upward,
    /// Forbidden workspace dependency originating from Tier 0 (`pkg.tier == 0`).
    #[verin(wire = "tier0_forbidden")]
    Tier0Forbidden,
}

/// Validated Cargo package identifier (`1..=64` ASCII alphanumeric, `-`, or `_` bytes).
#[verin::domain(bytes(1..=64), each_char(ascii_alphanumeric | '-' | '_'))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageName(String);

/// Const descriptor for a directed crate dependency edge `from -> to` in allowlists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct StaticCrateEdge {
    /// Dependent package name.
    pub(crate) from: &'static str,
    /// Dependency package name.
    pub(crate) to: &'static str,
}

impl StaticCrateEdge {
    /// Construct a static crate dependency edge descriptor `from -> to`.
    #[must_use]
    pub(crate) const fn new(from: &'static str, to: &'static str) -> Self {
        Self { from, to }
    }
}

/// Validated directed workspace dependency edge `from -> to` between two Cargo packages.
#[verin::model]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CrateEdge {
    /// Dependent package name.
    from: PackageName,
    /// Dependency package name.
    to: PackageName,
}

impl CrateEdge {
    /// Parse a [`StaticCrateEdge`] into a validated [`CrateEdge`].
    ///
    /// # Errors
    ///
    /// Returns an error if either endpoint is not a valid [`PackageName`].
    pub(crate) fn try_from_static(edge: StaticCrateEdge) -> Result<Self, String> {
        let from = PackageName::try_new(edge.from.to_owned())
            .map_err(|err| format!("invalid edge source package `{}`: {err}", edge.from))?;
        let to = PackageName::try_new(edge.to.to_owned())
            .map_err(|err| format!("invalid edge target package `{}`: {err}", edge.to))?;
        Ok(Self::new(from, to))
    }
}

impl fmt::Display for CrateEdge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} -> {}", self.from(), self.to())
    }
}

/// Architectural layer scope declared in `spec/GLOSSARY.md`'s `Scope` column.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GlossaryScope {
    /// Core layer terms.
    #[verin(wire = "core")]
    Core,
    /// Runtime and adapter layer terms.
    #[verin(wire = "runtime")]
    Runtime,
    /// CLI adapter containment terms.
    #[verin(wire = "adapter-cli")]
    AdapterCli,
    /// Plan DAG compiler terms.
    #[verin(wire = "plan")]
    Plan,
    /// Pattern atlas terms.
    #[verin(wire = "atlas")]
    Atlas,
    /// BABL feedback-loop and governance signal terms.
    #[verin(wire = "babl")]
    Babl,
}

/// Classification of a `pub trait` declared in `crates/`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PublicTraitKind {
    /// Injectable I/O or runtime boundary that must have a simulator `impl` in
    /// `crates/symbiote-sim/src/`.
    #[verin(wire = "Port")]
    Port,
    /// Pure value or domain abstraction that does not require a simulator port `impl`.
    #[verin(wire = "DomainTrait")]
    DomainTrait,
}

/// Closed set of Cargo manifest dependency table sections audited by `xtask`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DepSection {
    /// Normal `[dependencies]` table.
    #[verin(wire = "dependencies")]
    Dependencies,
    /// Development `[dev-dependencies]` table.
    #[verin(wire = "dev-dependencies")]
    DevDependencies,
    /// Build-script `[build-dependencies]` table.
    #[verin(wire = "build-dependencies")]
    BuildDependencies,
}

/// Canonical Verus proof-to-executable linkage tiers documented in `docs/verification.md`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VerusLinkageTier {
    /// Postconditions verified directly on executable Rust functions.
    #[verin(wire = "exec ensures")]
    ExecEnsures,
    /// Executable Rust code invokes Verus-verified helper predicates/checkers.
    #[verin(wire = "verified helper call")]
    VerifiedHelperCall,
    /// Formal model or specialized mirror bridged to runtime code via tests and DST.
    #[verin(wire = "model + tests/DST")]
    ModelAndTestsDst,
}

/// Validated Git object identifier (`7..=40` ASCII hexadecimal characters).
#[verin::domain(bytes(7..=40), each_char(ascii_hexdigit))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitOid(String);

/// Validated immutable 40-character lowercase Git commit SHA (used for `verin` rev pins).
#[verin::domain(bytes(40), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FullGitSha(String);

/// Normalized, bounded `plan.yaml` task identifier (`1..=128` ASCII bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | '/')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(String);

/// Uppercase ASCII prefix of a Gherkin [`ScenarioTag`] (`1..=32` bytes).
#[verin::domain(bytes(1..=32), each_char(ascii_uppercase))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScenarioTagPrefix(String);

/// ASCII numeric suffix of a Gherkin [`ScenarioTag`] (`1..=16` bytes).
#[verin::domain(bytes(1..=16), each_char(ascii_digit))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScenarioTagDigits(String);

/// Validated Gherkin scenario tag in canonical `@PREFIX-NN` form.
#[verin::model]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScenarioTag {
    /// Non-empty uppercase ASCII feature prefix (`A..=Z`).
    prefix: ScenarioTagPrefix,
    /// Non-empty ASCII numeric scenario suffix (`0..=9`).
    digits: ScenarioTagDigits,
}

impl ScenarioTag {
    /// Parse a canonical `@PREFIX-NN` scenario tag string.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` does not start with `'@'`, lacks a `'-'` separator,
    /// or violates [`ScenarioTagPrefix`] / [`ScenarioTagDigits`] bounds.
    pub(crate) fn parse_tag(raw: &str) -> Result<Self, String> {
        let body = raw
            .strip_prefix('@')
            .ok_or_else(|| format!("scenario tag `{raw}` must start with `@`"))?;
        let (prefix_raw, digits_raw) =
            body.split_once('-').ok_or_else(|| format!("scenario tag `{raw}` must contain `-`"))?;
        let prefix = ScenarioTagPrefix::try_new(prefix_raw.to_owned()).map_err(|err| {
            format!("invalid scenario tag prefix `{prefix_raw}` in `{raw}`: {err}")
        })?;
        let digits = ScenarioTagDigits::try_new(digits_raw.to_owned()).map_err(|err| {
            format!("invalid scenario tag digits `{digits_raw}` in `{raw}`: {err}")
        })?;
        Ok(Self::new(prefix, digits))
    }
}

impl fmt::Display for ScenarioTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{}-{}", self.prefix(), self.digits())
    }
}

/// Closed set of Gherkin step keywords audited for implementation leakage.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GherkinStepKeyword {
    /// `Given` precondition step.
    #[verin(wire = "Given")]
    Given,
    /// `When` action step.
    #[verin(wire = "When")]
    When,
    /// `Then` outcome step.
    #[verin(wire = "Then")]
    Then,
    /// `And` continuation step.
    #[verin(wire = "And")]
    And,
    /// `But` negative continuation step.
    #[verin(wire = "But")]
    But,
}

/// Closed set of structured provenance metadata keys enforced in `spec/PREFERENCES.md`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProvenanceKey {
    /// Motivating task identifier (`origin_task`).
    #[verin(wire = "origin_task")]
    OriginTask,
    /// Owning enforcement surface and status (`enforcement_owner`).
    #[verin(wire = "enforcement_owner")]
    EnforcementOwner,
    /// Concrete revision or retirement trigger (`Revisit when:`).
    #[verin(wire = "Revisit when:")]
    RevisitWhen,
}

/// Normalized non-empty structured provenance metadata field (`1..=1024` UTF-8 bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=1024))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NonEmptyProvenanceField(String);

/// One-based source line number (`1..=10_000_000`) backed by [`NonZeroU32`].
///
/// Zero is unrepresentable in layout and `Option<SourceLineNumber>` uses niche
/// optimization (`size_of::<Option<SourceLineNumber>>() == size_of::<u32>()`).
#[verin::domain(1..=10_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceLineNumber(NonZeroU32);

const _: () =
    assert!(std::mem::size_of::<Option<SourceLineNumber>>() == std::mem::size_of::<u32>());

/// One-based source column number (`1..=1_000_000`) backed by [`NonZeroU32`].
///
/// Zero is unrepresentable in layout and `Option<SourceColumnNumber>` uses niche
/// optimization (`size_of::<Option<SourceColumnNumber>>() == size_of::<u32>()`).
#[verin::domain(1..=1_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceColumnNumber(NonZeroU32);

const _: () =
    assert!(std::mem::size_of::<Option<SourceColumnNumber>>() == std::mem::size_of::<u32>());

/// Validated `ast-grep` diagnostic rule identifier (`1..=128` ASCII alphanumeric, `-`, or `_`).
#[verin::domain(bytes(1..=128), each_char(ascii_alphanumeric | '-' | '_'))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AuditRuleId(String);

/// Closed nine-verb `atomic-changes` commit subject verb set in canonical
/// transformation-priority order.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AtomicCommitVerb {
    /// Remove dead code, obsolete paths, or unused surfaces.
    #[verin(wire = "Remove")]
    Remove,
    /// Fix a defect or failing invariant.
    #[verin(wire = "Fix")]
    Fix,
    /// Move files, modules, or symbols without changing behavior.
    #[verin(wire = "Move")]
    Move,
    /// Rename identifiers, files, or symbols without changing behavior.
    #[verin(wire = "Rename")]
    Rename,
    /// Refactor internal structure without changing external behavior.
    #[verin(wire = "Refactor")]
    Refactor,
    /// Change existing behavior, configuration, or contracts.
    #[verin(wire = "Change")]
    Change,
    /// Add new behavior, types, checks, or documentation.
    #[verin(wire = "Add")]
    Add,
    /// Upgrade a dependency or pinned toolchain version.
    #[verin(wire = "Upgrade")]
    Upgrade,
    /// Downgrade a dependency or pinned toolchain version.
    #[verin(wire = "Downgrade")]
    Downgrade,
}

/// Execution mode for `cargo xtask dst-mutants`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DstMutantsMode {
    /// Execute diff-scoped mutations against `symbiote-sim --test sim_scenarios`.
    #[verin(wire = "run")]
    Run,
    /// List selected mutants (`--list`) without compiling or executing tests.
    #[verin(wire = "list")]
    List,
}

/// Bounded per-mutant timeout in seconds (`5..=600`) for `cargo xtask dst-mutants`.
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<MutantTimeoutSecs>` carries zero size overhead.
#[verin::domain(5..=600)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MutantTimeoutSecs(NonZeroU16);

const _: () =
    assert!(std::mem::size_of::<Option<MutantTimeoutSecs>>() == std::mem::size_of::<u16>());

/// Typed error returned when a CLI argument value starts with `-` (option injection).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LeadingDashError;

impl fmt::Display for LeadingDashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("value must not start with `-`")
    }
}

impl std::error::Error for LeadingDashError {}

/// Pure `verin` predicate rejecting values that start with `-` to prevent CLI flag injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NoLeadingDash;

impl verin::Predicate<str> for NoLeadingDash {
    type Error = LeadingDashError;

    fn check(value: &str) -> Result<(), Self::Error> {
        if value.starts_with('-') { Err(LeadingDashError) } else { Ok(()) }
    }
}

/// Validated Git base revision or range for `cargo xtask dst-mutants --base <REV>`
/// (`1..=256` safe ASCII revision bytes, never starting with `-`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=256),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | '/' | '~' | '^' | ':' | '@' | '{' | '}'),
    predicate(NoLeadingDash),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitBaseRef(String);

/// Validated path or glob filter for `cargo xtask dst-mutants --file <PATH>`
/// (`1..=512` single-line printable bytes, never starting with `-`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=512),
    printable_line,
    predicate(NoLeadingDash),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MutantsPathFilter(String);

/// Execution profile for opt-in `cargo xtask dst` deep-sweep runs.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DstSweepProfile {
    /// Fast bounded sweep running active `symbiote-sim` tests (`64` default seeds).
    #[verin(wire = "bounded")]
    Bounded,
    /// Deeper scheduled/opt-in sweep including `#[ignore]` stress tests (`256` default seeds).
    #[verin(wire = "deep")]
    Deep,
    /// Full soak sweep including `#[ignore]` stress tests (`1024` default seeds).
    #[verin(wire = "full")]
    Full,
}

/// Bounded seed count (`1..=100_000`) for `cargo xtask dst --seeds <COUNT>`.
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<DstSeedCount>` carries zero size overhead.
#[verin::domain(1..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DstSeedCount(NonZeroU32);

const _: () = assert!(std::mem::size_of::<Option<DstSeedCount>>() == std::mem::size_of::<u32>());

/// Bounded replay-confluence trial count (`1..=64`) for `cargo xtask dst --trials <COUNT>`.
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<DstConfluenceTrials>` carries zero size overhead.
#[verin::domain(1..=64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DstConfluenceTrials(NonZeroU8);

const _: () = assert!(
    std::mem::size_of::<Option<DstConfluenceTrials>>()
        == std::mem::size_of::<DstConfluenceTrials>()
);
const _: () = assert!(std::mem::size_of::<DstConfluenceTrials>() == std::mem::size_of::<u8>());

/// Validated `nextest` filter expression for `cargo xtask dst --filter <EXPR>`
/// (`1..=256` single-line printable bytes, never starting with `-`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=256),
    printable_line,
    predicate(NoLeadingDash),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DstFilterExpr(String);

/// Closed selection mode for `cargo xtask dst` test execution and receipt enforcement.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DstTrackSelectionMode {
    /// Run all `symbiote-sim` and `symbiote` (`app_dst`) tests and require a receipt from every `SEED_WINDOW_TRACKS` track.
    #[verin(wire = "all_tests")]
    AllTests,
    /// Run only the `SEED_WINDOW_TRACKS` tests in `sim_scenarios` and `app_dst` (`--seed-tracks-only`)
    /// and still require a receipt from every `SEED_WINDOW_TRACKS` track.
    #[verin(wire = "seed_tracks_only")]
    SeedTracksOnly,
    /// Run an operator-supplied `nextest` filter expression (`--filter <EXPR>`), allowing
    /// a non-empty subset of tracks (or zero tracks when no window flag was requested).
    #[verin(wire = "filtered")]
    Filtered,
}

/// Data-carrying selection for `cargo xtask dst` test execution and receipt enforcement.
///
/// Encoding `--seed-tracks-only` and `--filter <EXPR>` as mutually exclusive variants
/// makes combining the two flags unrepresentable by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DstTrackSelection {
    /// Run all `symbiote-sim` and `symbiote` (`app_dst`) tests and require a receipt from every `SEED_WINDOW_TRACKS` track.
    AllTests,
    /// Run only the `SEED_WINDOW_TRACKS` tests in `sim_scenarios` and `app_dst` (`--seed-tracks-only`)
    /// and still require a receipt from every `SEED_WINDOW_TRACKS` track.
    SeedTracksOnly,
    /// Run an operator-supplied `nextest` filter expression (`--filter <EXPR>`), allowing
    /// a non-empty subset of tracks (or zero tracks when no window flag was requested).
    Filtered(DstFilterExpr),
}

impl DstTrackSelection {
    /// Return the Verus-verified [`DstTrackSelectionMode`] for this selection.
    #[inline]
    #[must_use]
    pub const fn mode(&self) -> DstTrackSelectionMode {
        match self {
            Self::AllTests => DstTrackSelectionMode::AllTests,
            Self::SeedTracksOnly => DstTrackSelectionMode::SeedTracksOnly,
            Self::Filtered(_) => DstTrackSelectionMode::Filtered,
        }
    }

    /// Return `true` when every `SEED_WINDOW_TRACKS` track must produce a receipt.
    #[inline]
    #[must_use]
    pub const fn requires_all_seed_tracks(&self) -> bool {
        self.mode().requires_all_seed_tracks()
    }

    /// Return `true` when only the `SEED_WINDOW_TRACKS` tests in `sim_scenarios` and `app_dst` execute.
    #[inline]
    #[must_use]
    pub const fn is_seed_tracks_only(&self) -> bool {
        self.mode().is_seed_tracks_only()
    }
}

/// Validated positive GitHub pull request number (`1..=u32::MAX`) for
/// `cargo xtask pr <edit|merge> <PR>`.
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<PullRequestNumber>` carries zero size overhead.
#[verin::domain(1..=4_294_967_295)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PullRequestNumber(NonZeroU32);

const _: () =
    assert!(std::mem::size_of::<Option<PullRequestNumber>>() == std::mem::size_of::<u32>());

/// Validated place of a pull request in the merge line (`1..=u32::MAX`).
#[verin::domain(1..=4_294_967_295)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QueuePlace(NonZeroU32);

/// Typed error returned when a Git branch name violates Git refname safety rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvalidGitBranchNameError;

impl fmt::Display for InvalidGitBranchNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid Git branch name")
    }
}

impl std::error::Error for InvalidGitBranchNameError {}

/// Pure `verin` predicate enforcing safe Git branch refnames (no leading `-`,
/// no leading/trailing `/` or `.`, no `..`, `//`, `/.`, `@{`, or `.lock` suffix).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValidGitBranchName;

impl verin::Predicate<str> for ValidGitBranchName {
    type Error = InvalidGitBranchNameError;

    fn check(value: &str) -> Result<(), Self::Error> {
        let has_lock_segment = value.split('/').any(|segment| {
            std::path::Path::new(segment)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        });
        if value.starts_with('-')
            || value.starts_with('/')
            || value.ends_with('/')
            || value.starts_with('.')
            || value.ends_with('.')
            || value.contains("..")
            || value.contains("//")
            || value.contains("/.")
            || has_lock_segment
        {
            Err(InvalidGitBranchNameError)
        } else {
            Ok(())
        }
    }
}

/// Validated Git branch name for `cargo xtask pr <create|merge> --base <BRANCH>` and PR refs
/// (`1..=256` safe ASCII refname bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=256),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | '/'),
    predicate(ValidGitBranchName),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitBranchName(String);

/// Validated Git remote name for `cargo xtask pr <create|edit|merge> --remote <REMOTE>`
/// (`1..=128` safe ASCII bytes, never starting with `-`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.'),
    predicate(NoLeadingDash),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRemoteName(String);

/// Typed error returned when a GitHub `owner/repo` repository slug violates
/// strict owner or repository naming constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvalidRepoSlugError;

impl fmt::Display for InvalidRepoSlugError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid GitHub repository slug (expected `owner/repo`)")
    }
}

impl std::error::Error for InvalidRepoSlugError {}

/// Pure `verin` predicate enforcing strict GitHub `owner/repo` repository slug
/// constraints:
/// - exactly one `/` separating non-empty `owner` and `repo`
/// - `owner` uses `[A-Za-z0-9-]+` with no leading or trailing `-`
/// - `repo` uses `[A-Za-z0-9._-]+` with no leading `-`, is not `.`, and contains no `..`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValidRepoSlug;

impl verin::Predicate<str> for ValidRepoSlug {
    type Error = InvalidRepoSlugError;

    fn check(value: &str) -> Result<(), Self::Error> {
        let Some((owner, repo)) = value.split_once('/') else {
            return Err(InvalidRepoSlugError);
        };
        let valid_owner = !owner.is_empty()
            && !owner.starts_with('-')
            && !owner.ends_with('-')
            && owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        let valid_repo = !repo.is_empty()
            && !repo.starts_with('-')
            && repo != "."
            && !repo.contains("..")
            && !repo.contains('/');
        if valid_owner && valid_repo { Ok(()) } else { Err(InvalidRepoSlugError) }
    }
}

/// Validated GitHub `owner/repo` repository slug (`3..=200` safe ASCII bytes).
///
/// Rejects path traversal (`..`), query, fragment, and percent characters
/// (`?`, `#`, `%`), leading or trailing dashes on `owner`, leading dashes on
/// `repo`, whitespace, and control bytes.
#[verin::domain(
    normalize(trim_ascii),
    bytes(3..=200),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | '/'),
    predicate(ValidRepoSlug),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoSlug(String);

impl RepoSlug {
    /// Return the validated repository owner segment before `/`.
    #[must_use]
    pub fn owner(&self) -> &str {
        self.as_str().split_once('/').map_or(self.as_str(), |(owner, _)| owner)
    }

    /// Return the validated repository name segment after `/`.
    #[must_use]
    pub fn repo(&self) -> &str {
        self.as_str().split_once('/').map_or("", |(_, repo)| repo)
    }

    /// Return the host-qualified `github.com/<owner>/<repo>` repository
    /// identifier so `gh --repo` cannot be redirected by `GH_HOST`.
    #[must_use]
    pub fn github_host_qualified(&self) -> String {
        format!("github.com/{self}")
    }
}

mod check_runs {
    /// Closed set of dedicated post-failure fail-fast cancellation helper check
    /// run names emitted by `.github/workflows/ci.yml`.
    ///
    /// On green runs these helper jobs are skipped by their failure guard. They
    /// never count as passing verification gates and never satisfy required checks.
    #[verin::closed_set]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum FailFastHelperCheck {
        /// Post-failure cancellation watcher for `CI Gate`.
        #[verin(wire = "Fail-Fast Cancel (CI Gate)")]
        Ci,
        /// Post-failure cancellation watcher for `Supply-Chain Gate (cargo-deny)`.
        #[verin(wire = "Fail-Fast Cancel (Supply-Chain Gate)")]
        Deny,
        /// Post-failure cancellation watcher for `Coverage Gate`.
        #[verin(wire = "Fail-Fast Cancel (Coverage Gate)")]
        Coverage,
    }

    /// Closed set of pull-request-only verification gate check run names that
    /// `.github/workflows/ci.yml` intentionally skips on `workflow_dispatch` runs
    /// (such as `cargo xtask try-reparent` what-if CI).
    #[verin::closed_set]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum WorkflowDispatchSkippedCheck {
        /// Pull-request merge conflict gate skipped when `github.event_name != 'pull_request'`.
        #[verin(wire = "Merge Conflict Gate")]
        MergeConflictGate,
    }

    /// Classify a GitHub `CheckRun` name into its closed [`CheckRunRole`].
    #[must_use]
    pub(crate) fn classify_check_run_role(name: &str) -> CheckRunRole {
        if FailFastHelperCheck::parse(name).is_ok() {
            CheckRunRole::FailFastHelper
        } else if WorkflowDispatchSkippedCheck::parse(name).is_ok() {
            CheckRunRole::PullRequestOnlyGate
        } else {
            CheckRunRole::VerificationGate
        }
    }

    /// Classify a GitHub `CheckRun` `(status, conclusion)` pair into a closed
    /// outcome class for Verus-verified merge-gate decisions.
    #[must_use]
    pub(crate) fn classify_check_run_outcome(
        status: &str,
        conclusion: &str,
    ) -> CheckRunOutcomeClass {
        if !status.eq_ignore_ascii_case("completed") {
            return CheckRunOutcomeClass::OtherNonPassing;
        }
        if conclusion.eq_ignore_ascii_case("success") {
            CheckRunOutcomeClass::CompletedSuccess
        } else if conclusion.eq_ignore_ascii_case("skipped") {
            CheckRunOutcomeClass::CompletedSkipped
        } else if conclusion.eq_ignore_ascii_case("cancelled") {
            CheckRunOutcomeClass::CompletedCancelled
        } else {
            CheckRunOutcomeClass::OtherNonPassing
        }
    }

    verin::verus! {
        /// Closed outcome class of a GitHub `CheckRun` relevant to fail-closed merge gates.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum CheckRunOutcomeClass {
            /// `CheckRun` is `COMPLETED` with conclusion `SUCCESS`.
            CompletedSuccess,
            /// `CheckRun` is `COMPLETED` with conclusion `SKIPPED`.
            CompletedSkipped,
            /// `CheckRun` is `COMPLETED` with conclusion `CANCELLED`.
            CompletedCancelled,
            /// `CheckRun` is incomplete or concluded with any non-passing conclusion.
            OtherNonPassing,
        }

        /// Closed role of a GitHub `CheckRun` in `.github/workflows/ci.yml`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum CheckRunRole {
            /// Standard verification gate that must conclude `SUCCESS`.
            VerificationGate,
            /// Pull-request-only verification gate skipped by design on `workflow_dispatch`.
            PullRequestOnlyGate,
            /// Post-failure fail-fast cancellation helper (never counts as a passing gate).
            FailFastHelper,
        }

        /// Closed evaluation scope for head check-run evaluation.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum HeadCheckScope {
            /// Pull request head evaluated by `cargo xtask pr merge`.
            PullRequestHead,
            /// Temporary ref evaluated by `cargo xtask try-reparent` after `workflow_dispatch`.
            WorkflowDispatchWhatIf,
        }

        /// Decision for evaluating one `CheckRun` on a PR head or what-if commit.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum HeadCheckRunDecision {
            /// Verification gate passed and counts toward required and non-empty passing checks.
            Pass,
            /// Non-gate helper or intentionally event-skipped check that does not fail the run
            /// and never counts as a passing verification gate.
            Ignore,
            /// Reject the commit fail-closed.
            Reject,
        }

        /// Specification decision for one `CheckRun` on a PR head or what-if commit.
        pub open spec fn spec_decide_head_check_run(
            outcome: CheckRunOutcomeClass,
            role: CheckRunRole,
            scope: HeadCheckScope,
            is_required: bool,
            has_same_name_passing_run: bool,
        ) -> HeadCheckRunDecision {
            match (outcome, role) {
                (CheckRunOutcomeClass::CompletedSuccess, CheckRunRole::FailFastHelper) => {
                    if is_required {
                        HeadCheckRunDecision::Reject
                    } else {
                        HeadCheckRunDecision::Ignore
                    }
                }
                (CheckRunOutcomeClass::CompletedSuccess, _) => HeadCheckRunDecision::Pass,
                (CheckRunOutcomeClass::CompletedSkipped, CheckRunRole::FailFastHelper)
                    if !is_required =>
                {
                    HeadCheckRunDecision::Ignore
                }
                (CheckRunOutcomeClass::CompletedSkipped, CheckRunRole::PullRequestOnlyGate)
                    if has_same_name_passing_run
                        || (matches!(scope, HeadCheckScope::WorkflowDispatchWhatIf)
                            && !is_required) =>
                {
                    HeadCheckRunDecision::Ignore
                }
                _ => HeadCheckRunDecision::Reject,
            }
        }

        /// Decide whether one `CheckRun` on a PR head or what-if commit passes as a
        /// verification gate, is ignored without counting as passed, or fails closed.
        #[inline]
        #[must_use]
        pub const fn decide_head_check_run(
            outcome: CheckRunOutcomeClass,
            role: CheckRunRole,
            scope: HeadCheckScope,
            is_required: bool,
            has_same_name_passing_run: bool,
        ) -> (out: HeadCheckRunDecision)
            ensures
                out == spec_decide_head_check_run(
                    outcome,
                    role,
                    scope,
                    is_required,
                    has_same_name_passing_run,
                ),
                (out == HeadCheckRunDecision::Pass)
                    <==> (outcome == CheckRunOutcomeClass::CompletedSuccess
                        && role != CheckRunRole::FailFastHelper),
                (role == CheckRunRole::FailFastHelper) ==> (out != HeadCheckRunDecision::Pass),
                (is_required && !has_same_name_passing_run)
                    ==> (out != HeadCheckRunDecision::Ignore),
                (role == CheckRunRole::VerificationGate
                    && outcome == CheckRunOutcomeClass::CompletedSkipped)
                    ==> (out == HeadCheckRunDecision::Reject),
                (scope == HeadCheckScope::PullRequestHead
                    && role != CheckRunRole::FailFastHelper
                    && !has_same_name_passing_run
                    && outcome == CheckRunOutcomeClass::CompletedSkipped)
                    ==> (out == HeadCheckRunDecision::Reject),
        {
            match (outcome, role) {
                (CheckRunOutcomeClass::CompletedSuccess, CheckRunRole::FailFastHelper) => {
                    if is_required {
                        HeadCheckRunDecision::Reject
                    } else {
                        HeadCheckRunDecision::Ignore
                    }
                }
                (CheckRunOutcomeClass::CompletedSuccess, _) => HeadCheckRunDecision::Pass,
                (CheckRunOutcomeClass::CompletedSkipped, CheckRunRole::FailFastHelper)
                    if !is_required =>
                {
                    HeadCheckRunDecision::Ignore
                }
                (CheckRunOutcomeClass::CompletedSkipped, CheckRunRole::PullRequestOnlyGate)
                    if has_same_name_passing_run
                        || (matches!(scope, HeadCheckScope::WorkflowDispatchWhatIf)
                            && !is_required) =>
                {
                    HeadCheckRunDecision::Ignore
                }
                _ => HeadCheckRunDecision::Reject,
            }
        }

        /// Decision for evaluating one `CheckRun` on an ancestor commit.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum AncestorCheckRunDecision {
            /// Check passed or is an allowed skipped check.
            Accept,
            /// Reject the ancestor commit fail-closed.
            Reject,
        }

        /// Specification decision for one `CheckRun` on an ancestor commit. A skipped
        /// PR-only gate says nothing there: it judges the head of a pull request, and
        /// a `workflow_dispatch` run always skips it.
        pub open spec fn spec_decide_ancestor_check_run(
            outcome: CheckRunOutcomeClass,
            role: CheckRunRole,
        ) -> AncestorCheckRunDecision {
            match (outcome, role) {
                (CheckRunOutcomeClass::CompletedSuccess, _)
                | (
                    CheckRunOutcomeClass::CompletedSkipped,
                    CheckRunRole::FailFastHelper | CheckRunRole::PullRequestOnlyGate,
                ) => AncestorCheckRunDecision::Accept,
                _ => AncestorCheckRunDecision::Reject,
            }
        }

        /// Decide whether one `CheckRun` on an ancestor commit is accepted or rejected.
        #[inline]
        #[must_use]
        pub const fn decide_ancestor_check_run(
            outcome: CheckRunOutcomeClass,
            role: CheckRunRole,
        ) -> (out: AncestorCheckRunDecision)
            ensures
                out == spec_decide_ancestor_check_run(outcome, role),
                matches!(
                    outcome,
                    CheckRunOutcomeClass::CompletedCancelled | CheckRunOutcomeClass::OtherNonPassing
                ) ==> (out == AncestorCheckRunDecision::Reject),
                (outcome == CheckRunOutcomeClass::CompletedSkipped)
                    ==> ((out == AncestorCheckRunDecision::Accept)
                        <==> (role != CheckRunRole::VerificationGate)),
        {
            match (outcome, role) {
                (CheckRunOutcomeClass::CompletedSuccess, _)
                | (
                    CheckRunOutcomeClass::CompletedSkipped,
                    CheckRunRole::FailFastHelper | CheckRunRole::PullRequestOnlyGate,
                ) => AncestorCheckRunDecision::Accept,
                _ => AncestorCheckRunDecision::Reject,
            }
        }

        /// Prove that a required status check without a co-occurring same-name pass
        /// can never be ignored on a PR head or what-if commit.
        pub proof fn lemma_required_check_never_ignored_without_same_name_pass(
            outcome: CheckRunOutcomeClass,
            role: CheckRunRole,
            scope: HeadCheckScope,
        )
            ensures
                spec_decide_head_check_run(outcome, role, scope, true, false)
                    != HeadCheckRunDecision::Ignore,
        {
        }

        /// Prove that a fail-fast cancellation helper can never count as a passing verification gate.
        pub proof fn lemma_fail_fast_helper_never_passes_head_check(
            outcome: CheckRunOutcomeClass,
            scope: HeadCheckScope,
            is_required: bool,
            has_same_name_passing_run: bool,
        )
            ensures
                spec_decide_head_check_run(
                    outcome,
                    CheckRunRole::FailFastHelper,
                    scope,
                    is_required,
                    has_same_name_passing_run,
                ) != HeadCheckRunDecision::Pass,
        {
        }

        /// Prove that on a PR head without a co-occurring same-name pass, any
        /// non-helper `SKIPPED` check run (including `Merge Conflict Gate`) is
        /// always rejected.
        pub proof fn lemma_pr_head_rejects_unmatched_non_helper_skipped_checks(
            role: CheckRunRole,
            is_required: bool,
        )
            requires
                role != CheckRunRole::FailFastHelper,
            ensures
                spec_decide_head_check_run(
                    CheckRunOutcomeClass::CompletedSkipped,
                    role,
                    HeadCheckScope::PullRequestHead,
                    is_required,
                    false,
                ) == HeadCheckRunDecision::Reject,
        {
        }

        /// A PR-only skipped check is ignored when the same commit also has a passing run.
        pub proof fn lemma_cooccurring_pr_only_skipped_check_accepted(is_required: bool)
            ensures
                spec_decide_head_check_run(
                    CheckRunOutcomeClass::CompletedSkipped,
                    CheckRunRole::PullRequestOnlyGate,
                    HeadCheckScope::PullRequestHead,
                    is_required,
                    true,
                ) == HeadCheckRunDecision::Ignore,
        {
        }

        /// Failed, incomplete, and cancelled runs block every check evaluation scope.
        pub proof fn lemma_non_passing_always_rejected_everywhere(
            outcome: CheckRunOutcomeClass,
            role: CheckRunRole,
            scope: HeadCheckScope,
            is_required: bool,
            has_same_name_passing_run: bool,
        )
            requires
                matches!(
                    outcome,
                    CheckRunOutcomeClass::CompletedCancelled | CheckRunOutcomeClass::OtherNonPassing
                ),
            ensures
                spec_decide_head_check_run(
                    outcome, role, scope, is_required, has_same_name_passing_run,
                ) == HeadCheckRunDecision::Reject,
                spec_decide_ancestor_check_run(outcome, role) == AncestorCheckRunDecision::Reject,
        {
        }

        /// A run accepted on the PR head also satisfies the rule for ancestor runs.
        pub proof fn lemma_pr_head_acceptance_implies_ancestor_acceptance(
            outcome: CheckRunOutcomeClass,
            role: CheckRunRole,
            is_required: bool,
            has_same_name_passing_run: bool,
        )
            ensures
                (spec_decide_head_check_run(
                    outcome, role, HeadCheckScope::PullRequestHead,
                    is_required, has_same_name_passing_run,
                ) != HeadCheckRunDecision::Reject)
                    ==> (spec_decide_ancestor_check_run(outcome, role)
                        == AncestorCheckRunDecision::Accept),
        {
        }

        /// Prove that any standard verification gate concluding `SKIPPED` is
        /// rejected fail-closed on PR heads, `workflow_dispatch` what-if runs,
        /// and ancestor commits alike.
        pub proof fn lemma_verification_gate_skipped_always_rejected_everywhere(
            scope: HeadCheckScope,
            is_required: bool,
            has_same_name_passing_run: bool,
        )
            ensures
                spec_decide_head_check_run(
                    CheckRunOutcomeClass::CompletedSkipped,
                    CheckRunRole::VerificationGate,
                    scope,
                    is_required,
                    has_same_name_passing_run,
                ) == HeadCheckRunDecision::Reject,
                spec_decide_ancestor_check_run(
                    CheckRunOutcomeClass::CompletedSkipped,
                    CheckRunRole::VerificationGate,
                ) == AncestorCheckRunDecision::Reject,
        {
        }
    }
}

#[cfg(test)]
pub(crate) use check_runs::WorkflowDispatchSkippedCheck;
pub(crate) use check_runs::{
    AncestorCheckRunDecision, CheckRunOutcomeClass, CheckRunRole, FailFastHelperCheck,
    HeadCheckRunDecision, HeadCheckScope, classify_check_run_outcome, classify_check_run_role,
    decide_ancestor_check_run, decide_head_check_run,
};

/// Closed set of GitHub pull request lifecycle states returned by `gh pr view`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrState {
    /// Pull request is open and eligible for merge checks.
    #[verin(wire = "OPEN")]
    Open,
    /// Pull request was closed without merging.
    #[verin(wire = "CLOSED")]
    Closed,
    /// Pull request is already merged.
    #[verin(wire = "MERGED")]
    Merged,
}

/// Closed set of GitHub pull request mergeability states returned by `gh pr view`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrMergeableState {
    /// Pull request has no merge conflicts with its base branch.
    #[verin(wire = "MERGEABLE")]
    Mergeable,
    /// Pull request has merge conflicts with its base branch.
    #[verin(wire = "CONFLICTING")]
    Conflicting,
    /// GitHub has not finished computing mergeability yet.
    #[verin(wire = "UNKNOWN")]
    Unknown,
}

/// Closed set of GitHub `mergeStateStatus` values returned by `gh pr view`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrMergeStateStatus {
    /// Head branch is behind the base branch.
    #[verin(wire = "BEHIND")]
    Behind,
    /// Merge is blocked by branch protection, rulesets, or required checks/reviews.
    #[verin(wire = "BLOCKED")]
    Blocked,
    /// Mergeable and all required checks and policies pass.
    #[verin(wire = "CLEAN")]
    Clean,
    /// Merge commit cannot be cleanly created.
    #[verin(wire = "DIRTY")]
    Dirty,
    /// Pull request is marked as a draft.
    #[verin(wire = "DRAFT")]
    Draft,
    /// Mergeable with repository pre-receive hooks active.
    #[verin(wire = "HAS_HOOKS")]
    HasHooks,
    /// Merge state cannot currently be determined.
    #[verin(wire = "UNKNOWN")]
    Unknown,
    /// Mergeable with non-passing non-required status checks.
    #[verin(wire = "UNSTABLE")]
    Unstable,
}

/// Closed three-variant planted-defect canary target track taxonomy for
/// `cargo xtask dst-canary` covering kernel, file store, and application tracks.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DstCanaryTarget {
    /// Kernel command fuzzing track (`kernel_commands`).
    #[verin(wire = "kernel")]
    Kernel,
    /// Durable file-store world track (`durable_worlds`).
    #[verin(wire = "file-store")]
    FileStore,
    /// In-process application crash-and-resume track (`app_crash_and_resume`).
    #[verin(wire = "app")]
    App,
}

/// Closed four-variant target selector for `cargo xtask dst-canary --target`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DstCanarySelection {
    /// Run all three canary tracks (kernel, file store, and app).
    #[verin(wire = "all")]
    All,
    /// Run only the kernel track canary.
    #[verin(wire = "kernel")]
    Kernel,
    /// Run only the file-store track canary.
    #[verin(wire = "file-store")]
    FileStore,
    /// Run only the application track canary.
    #[verin(wire = "app")]
    App,
}

impl DstCanarySelection {
    /// Return the ordered slice of [`DstCanaryTarget`]s selected by `self`.
    #[must_use]
    pub const fn targets(self) -> &'static [DstCanaryTarget] {
        match self {
            Self::All => DstCanaryTarget::members(),
            Self::Kernel => &[DstCanaryTarget::Kernel],
            Self::FileStore => &[DstCanaryTarget::FileStore],
            Self::App => &[DstCanaryTarget::App],
        }
    }
}

/// Bounded seeds-per-window count (`1..=16`) for `cargo xtask dst-canary`.
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<CanaryWindowSize>` carries zero size overhead.
#[verin::domain(1..=16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanaryWindowSize(NonZeroU8);

const _: () = assert!(std::mem::size_of::<Option<CanaryWindowSize>>() == std::mem::size_of::<u8>());

/// Bounded per-pass watch budget in seconds (`30..=3_600`) for `cargo xtask dst-canary`.
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<CanaryPassBudgetSecs>` carries zero size overhead.
#[verin::domain(30..=3_600)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanaryPassBudgetSecs(NonZeroU16);

const _: () =
    assert!(std::mem::size_of::<Option<CanaryPassBudgetSecs>>() == std::mem::size_of::<u16>());

/// Closed set of GitHub `reviewDecision` values returned by `gh pr view`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrReviewDecision {
    /// Pull request has received approving review.
    #[verin(wire = "APPROVED")]
    Approved,
    /// Reviewer requested changes that block merge.
    #[verin(wire = "CHANGES_REQUESTED")]
    ChangesRequested,
    /// Required approving review has not yet been satisfied.
    #[verin(wire = "REVIEW_REQUIRED")]
    ReviewRequired,
}

/// Closed set of target base selections evaluated by `cargo xtask try-reparent`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReparentTargetKind {
    /// Current tip of `<remote>/<grandparent>` (enables direct fast-forward).
    #[verin(wire = "grandparent-head")]
    GrandparentHead,
    /// Child fork point `git merge-base <parent> <grandparent>` fallback.
    #[verin(wire = "fork-point")]
    ForkPoint,
    /// Minimal unmerged prefix commit on `<parent>` selected by binary search.
    #[verin(wire = "parent-prefix")]
    ParentPrefix,
}

/// Closed set of hosted Linux what-if CI outcomes for `cargo xtask try-reparent`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WhatIfCiState {
    /// Hosted what-if CI was not requested (`--push-what-if` and `--collapse` absent).
    #[verin(wire = "not-requested")]
    NotRequested,
    /// Reparented HEAD was pushed to the probe ref and hosted CI was newly dispatched.
    #[verin(wire = "dispatched")]
    Dispatched,
    /// Existing hosted what-if CI probe is already queued or running without duplicate dispatch.
    #[verin(wire = "pending")]
    Pending,
    /// All required grandparent checks passed on the reparented HEAD SHA.
    #[verin(wire = "passed")]
    Passed,
}

mod try_reparent_proofs {
    #[cfg(verus_keep_ghost)]
    use vstd::prelude::use_type_invariant;

    verin::verus! {
        /// Closed verdict class of hosted what-if CI check runs for `try-reparent`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum WhatIfVerdictKind {
            /// No verification check runs observed on the candidate SHA yet.
            Empty,
            /// One or more required checks are still queued, running, or missing.
            Pending,
            /// All required checks passed on the candidate SHA.
            Passed,
            /// At least one check failed or was rejected fail-closed.
            Failed,
        }

        /// Closed action selected by `try-reparent --push-what-if` for a hosted CI verdict.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum PushAction {
            /// Candidate checks passed and require no new dispatch.
            AcceptPassed,
            /// Preserve the pending remote probe ref without duplicating dispatch.
            PreservePending,
            /// Push the candidate ref with lease and trigger `workflow_dispatch` CI.
            DispatchWorkflow,
        }

        /// Closed action selected by `try-reparent --collapse` for a hosted CI verdict.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum CollapseAction {
            /// Candidate checks passed and may proceed to Stage 3 RTI and promotion.
            AcceptPassed,
            /// Preserve the pending remote probe ref and fail closed until green.
            WaitOnPending,
            /// Preserve any existing remote probe ref and require prior `--push-what-if`.
            RequirePriorDispatch,
            /// Delete the failed remote probe ref with lease and fail closed.
            DeleteProbeAndFail,
        }

        /// Closed relationship between local and remote tips of the parent branch.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ParentTipRelation {
            /// Parent exists only locally and was confirmed absent on the remote.
            LocalOnly,
            /// Parent exists only on the remote tracking ref.
            RemoteOnly,
            /// Local and remote parent refs point to the same commit SHA.
            Equal,
            /// Local parent ref is strictly ahead of the remote tracking ref.
            LocalAhead,
            /// Remote parent ref is strictly ahead of the local ref.
            RemoteAhead,
            /// Local and remote parent refs have diverged without ancestry.
            Diverged,
        }

        /// Closed resolution decision for selecting the canonical parent tip.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ParentTipChoice {
            /// Use the local `refs/heads/<parent>` commit SHA.
            UseLocal,
            /// Use the fetched `refs/remotes/<remote>/<parent>` commit SHA.
            UseRemote,
            /// Refuse to proceed because local and remote parent tips diverged.
            RejectDiverged,
        }

        /// Specification for strictly monotonic saturating deterministic committer timestamp.
        pub open spec fn spec_next_deterministic_committer_timestamp(
            prev_ts: u64,
            source_ts: u64,
        ) -> u64 {
            let min_next: u64 = if prev_ts == u64::MAX { u64::MAX } else { (prev_ts + 1) as u64 };
            if source_ts >= min_next { source_ts } else { min_next }
        }

        /// Compute the deterministic replay committer timestamp strictly after `prev_ts`
        /// (saturating at `u64::MAX`) while preserving `source_ts` when already strictly newer.
        #[inline]
        #[must_use]
        pub const fn next_deterministic_committer_timestamp(prev_ts: u64, source_ts: u64) -> (out: u64)
            ensures
                out == spec_next_deterministic_committer_timestamp(prev_ts, source_ts),
                out >= source_ts,
                prev_ts < u64::MAX ==> out > prev_ts,
                prev_ts == u64::MAX ==> out == u64::MAX,
        {
            let min_next = if prev_ts == u64::MAX { u64::MAX } else { prev_ts + 1 };
            if source_ts >= min_next { source_ts } else { min_next }
        }

        /// Compute overflow-free binary-search midpoint in `[lo, hi)`.
        #[inline]
        #[must_use]
        pub const fn bisect_midpoint(lo: usize, hi: usize) -> (mid: usize)
            requires
                lo < hi,
            ensures
                lo <= mid && mid < hi,
                mid == lo + (hi - lo) / 2,
        {
            lo + (hi - lo) / 2
        }

        /// Exit code returned by `xtask` itself for `cargo xtask check` and
        /// `cargo xtask rti` when a candidate is confirmed rejected (`0` pass,
        /// `3` confirmed rejection, and `1` for all other `xtask`, CLI, or raw
        /// `rti` exit-`2` errors, while outer `cargo` may exit `101` before
        /// `xtask` runs and signal termination yields `None`).
        pub const GATE_REJECTED_EXIT_CODE: u8 = 3;

        /// Closed outcome class of a subprocess verification gate (`cargo xtask check` / `rti`).
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum GateExit {
            Passed,
            Rejected,
            Infrastructure,
        }

        /// Specification classifier for subprocess gate exit codes.
        pub open spec fn spec_classify_gate_exit(status_code: Option<i32>) -> GateExit {
            match status_code {
                Some(0i32) => GateExit::Passed,
                Some(code) if code == GATE_REJECTED_EXIT_CODE as i32 => GateExit::Rejected,
                _ => GateExit::Infrastructure,
            }
        }

        /// Classify a subprocess gate's exit status into [`GateExit`].
        ///
        /// Proves that signal termination (`None`) and generic/tool failures (any code other
        /// than `0` or `GATE_REJECTED_EXIT_CODE`) never classify as `Rejected`.
        #[inline]
        #[must_use]
        pub const fn classify_gate_exit(status_code: Option<i32>) -> (out: GateExit)
            ensures
                out == spec_classify_gate_exit(status_code),
                status_code is None ==> out == GateExit::Infrastructure,
                (out == GateExit::Passed) <==> (status_code == Some(0i32)),
                (out == GateExit::Rejected) <==> (status_code == Some(GATE_REJECTED_EXIT_CODE as i32)),
        {
            match status_code {
                Some(0) => GateExit::Passed,
                Some(code) if code == GATE_REJECTED_EXIT_CODE as i32 => GateExit::Rejected,
                _ => GateExit::Infrastructure,
            }
        }

        /// Closed outcome class of a `git cherry-pick` replay step.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ReplayExit {
            /// Commit applied cleanly (`status == Some(0)`).
            Applied,
            /// Commit hit a confirmed merge conflict or empty cherry-pick (`status == Some(1)` with conflict evidence).
            Conflict,
            /// Non-conflict Git/signal/fatal failure (`None`, `128`, or unconfirmed non-zero exit).
            Infrastructure,
        }

        /// Specification classifier for `git cherry-pick` exit status and conflict evidence.
        pub open spec fn spec_classify_replay_exit(
            status_code: Option<i32>,
            confirmed_conflict: bool,
        ) -> ReplayExit {
            match status_code {
                Some(0i32) => ReplayExit::Applied,
                Some(1i32) if confirmed_conflict => ReplayExit::Conflict,
                _ => ReplayExit::Infrastructure,
            }
        }

        /// Classify a `git cherry-pick` invocation into [`ReplayExit`].
        ///
        /// Proves that signal termination (`None`), fatal Git errors (`Some(128)`), and any
        /// non-zero exit lacking affirmative conflict evidence classify as `Infrastructure`
        /// rather than a replay conflict.
        #[inline]
        #[must_use]
        pub const fn classify_replay_exit(
            status_code: Option<i32>,
            confirmed_conflict: bool,
        ) -> (out: ReplayExit)
            ensures
                out == spec_classify_replay_exit(status_code, confirmed_conflict),
                status_code is None ==> out == ReplayExit::Infrastructure,
                status_code == Some(128i32) ==> out == ReplayExit::Infrastructure,
                (!confirmed_conflict && status_code != Some(0i32))
                    ==> out == ReplayExit::Infrastructure,
                (out == ReplayExit::Applied) <==> (status_code == Some(0i32)),
                (out == ReplayExit::Conflict) <==> (status_code == Some(1i32) && confirmed_conflict),
        {
            match status_code {
                Some(0) => ReplayExit::Applied,
                Some(1) if confirmed_conflict => ReplayExit::Conflict,
                _ => ReplayExit::Infrastructure,
            }
        }

        /// Closed probe outcome fed to [`BisectWindow::step`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum BisectProbeOutcome {
            Passed,
            Failed,
        }

        /// Verified half-open binary-search window `[lo, hi)` over `0..len` candidate indices.
        ///
        /// `hi == len` denotes that no passing candidate has been found yet, while
        /// `hi < len` uniquely represents the shortest passing candidate index discovered so far.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct BisectWindow {
            len: usize,
            lo: usize,
            hi: usize,
        }

        impl BisectWindow {
            /// Representation invariant enforced on every [`BisectWindow`] value.
            #[verifier::type_invariant]
            spec fn wf(self) -> bool {
                self.lo <= self.hi && self.hi <= self.len
            }

            /// Ghost length of the search domain.
            pub closed spec fn spec_len(&self) -> usize {
                self.len
            }

            /// Ghost inclusive lower bound of the active search window.
            pub closed spec fn spec_lo(&self) -> usize {
                self.lo
            }

            /// Ghost exclusive upper bound of the active search window.
            pub closed spec fn spec_hi(&self) -> usize {
                self.hi
            }

            /// Ghost derived best passing index (`Some(hi)` iff `hi < len`).
            pub open spec fn spec_best(&self) -> Option<usize> {
                if self.spec_hi() < self.spec_len() {
                    Some(self.spec_hi())
                } else {
                    None
                }
            }

            /// Specification constructor for an initial window over `0..len`.
            pub closed spec fn spec_new(len: usize) -> Self {
                Self { len, lo: 0, hi: len }
            }

            /// Specification transition advancing `self` at its internal midpoint for `outcome`.
            pub closed spec fn spec_step(self, outcome: BisectProbeOutcome) -> Self {
                let mid = (self.lo + (self.hi - self.lo) / 2) as usize;
                match outcome {
                    BisectProbeOutcome::Passed => Self { len: self.len, lo: self.lo, hi: mid },
                    BisectProbeOutcome::Failed => Self { len: self.len, lo: (mid + 1) as usize, hi: self.hi },
                }
            }

            /// Construct an initial binary-search window spanning `0..len`.
            #[inline]
            #[must_use]
            pub const fn new(len: usize) -> (out: Self)
                ensures
                    out == Self::spec_new(len),
                    out.spec_len() == len,
                    out.spec_lo() == 0,
                    out.spec_hi() == len,
                    out.spec_best() is None,
            {
                Self { len, lo: 0, hi: len }
            }

            /// Return the next in-bounds midpoint `mid` in `[lo, hi)`, or `None` when converged.
            #[inline]
            #[must_use]
            pub const fn next_mid(&self) -> (out: Option<usize>)
                ensures
                    (out is Some) <==> (self.spec_lo() < self.spec_hi()),
                    out matches Some(m) ==> (
                        self.spec_lo() <= m
                            && m < self.spec_hi()
                            && m < self.spec_len()
                            && m == self.spec_lo() + (self.spec_hi() - self.spec_lo()) / 2
                    ),
            {
                proof { use_type_invariant(self); }
                if self.lo < self.hi { Some(bisect_midpoint(self.lo, self.hi)) } else { None }
            }

            /// Advance the search window using its internally computed midpoint and probe `outcome`.
            #[inline]
            #[must_use]
            pub const fn step(self, outcome: BisectProbeOutcome) -> (out: Self)
                requires
                    self.spec_lo() < self.spec_hi(),
                ensures
                    out == self.spec_step(outcome),
                    out.spec_len() == self.spec_len(),
                    (out.spec_hi() - out.spec_lo()) < (self.spec_hi() - self.spec_lo()),
            {
                proof { use_type_invariant(&self); }
                let mid = bisect_midpoint(self.lo, self.hi);
                match outcome {
                    BisectProbeOutcome::Passed => Self { len: self.len, lo: self.lo, hi: mid },
                    BisectProbeOutcome::Failed => Self { len: self.len, lo: mid + 1, hi: self.hi },
                }
            }

            /// Return the shortest passing candidate index found so far, if any.
            #[inline]
            #[must_use]
            pub const fn best(&self) -> (out: Option<usize>)
                ensures
                    out == self.spec_best(),
                    out matches Some(b) ==> b < self.spec_len(),
            {
                proof { use_type_invariant(self); }
                if self.hi < self.len { Some(self.hi) } else { None }
            }
        }

        /// Upward-closed monotonicity predicate over candidate domain `0..len`.
        pub open spec fn spec_bisect_monotone(len: usize, pred: spec_fn(usize) -> bool) -> bool {
            forall|i: usize, j: usize|
                i <= j && j < len && #[trigger] pred(i) ==> #[trigger] pred(j)
        }

        /// Inductive loop invariant linking a [`BisectWindow`] to a predicate `pred`:
        /// every index strictly below `lo` fails `pred`, and whenever `hi < len`, `hi` passes `pred`.
        pub open spec fn spec_bisect_consistent(
            w: BisectWindow,
            pred: spec_fn(usize) -> bool,
        ) -> bool {
            w.spec_lo() <= w.spec_hi()
                && w.spec_hi() <= w.spec_len()
                && (forall|i: usize| i < w.spec_lo() ==> !#[trigger] pred(i))
                && (w.spec_hi() < w.spec_len() ==> #[trigger] pred(w.spec_hi()))
        }

        /// Base case: an initial [`BisectWindow::spec_new`] satisfies [`spec_bisect_consistent`].
        pub proof fn lemma_bisect_window_new_consistent(len: usize, pred: spec_fn(usize) -> bool)
            ensures
                spec_bisect_consistent(BisectWindow::spec_new(len), pred),
        {
        }

        /// Inductive step: advancing a consistent window with the true `pred(mid)` outcome
        /// preserves [`spec_bisect_consistent`] and strictly decreases `hi - lo`.
        pub proof fn lemma_bisect_window_step_consistent(
            w: BisectWindow,
            pred: spec_fn(usize) -> bool,
            outcome: BisectProbeOutcome,
        )
            requires
                spec_bisect_monotone(w.spec_len(), pred),
                spec_bisect_consistent(w, pred),
                w.spec_lo() < w.spec_hi(),
                (outcome == BisectProbeOutcome::Passed)
                    <==> pred((w.spec_lo() + (w.spec_hi() - w.spec_lo()) / 2) as usize),
            ensures
                spec_bisect_consistent(w.spec_step(outcome), pred),
                (w.spec_step(outcome).spec_hi() - w.spec_step(outcome).spec_lo())
                    < (w.spec_hi() - w.spec_lo()),
        {
            let mid = (w.spec_lo() + (w.spec_hi() - w.spec_lo()) / 2) as usize;
            match outcome {
                BisectProbeOutcome::Passed => {}
                BisectProbeOutcome::Failed => {
                    assert forall|i: usize| i < mid + 1 implies !#[trigger] pred(i) by {
                        if pred(i) {
                            assert(i <= mid && mid < w.spec_len());
                            assert(pred(mid));
                        }
                    };
                }
            }
        }

        /// Convergence corollary: a converged consistent window yields the unique minimum
        /// passing index (or `None` iff no index in `0..len` passes `pred`).
        pub proof fn lemma_bisect_window_minimality(w: BisectWindow, pred: spec_fn(usize) -> bool)
            requires
                spec_bisect_consistent(w, pred),
                w.spec_lo() == w.spec_hi(),
            ensures
                match w.spec_best() {
                    Some(b) => b < w.spec_len() && pred(b) && forall|k: usize| k < b ==> !#[trigger] pred(k),
                    None => forall|k: usize| k < w.spec_len() ==> !#[trigger] pred(k),
                },
        {
        }

        /// Specification action for `try-reparent --push-what-if`.
        pub open spec fn spec_decide_push_what_if_action(
            verdict: WhatIfVerdictKind,
        ) -> PushAction {
            match verdict {
                WhatIfVerdictKind::Passed => PushAction::AcceptPassed,
                WhatIfVerdictKind::Pending => PushAction::PreservePending,
                WhatIfVerdictKind::Empty | WhatIfVerdictKind::Failed => {
                    PushAction::DispatchWorkflow
                }
            }
        }

        /// Decide the hosted what-if CI probe action for `--push-what-if`.
        ///
        /// Proves `Passed` never re-dispatches, `Pending` preserves the remote probe without
        /// duplicate dispatch, and `Empty` or `Failed` re-dispatches via `workflow_dispatch`.
        #[inline]
        #[must_use]
        pub const fn decide_push_what_if_action(verdict: WhatIfVerdictKind) -> (out: PushAction)
            ensures
                out == spec_decide_push_what_if_action(verdict),
                (verdict == WhatIfVerdictKind::Passed) ==> (out == PushAction::AcceptPassed),
                (verdict == WhatIfVerdictKind::Pending) ==> (out == PushAction::PreservePending),
                (verdict == WhatIfVerdictKind::Empty || verdict == WhatIfVerdictKind::Failed)
                    ==> (out == PushAction::DispatchWorkflow),
        {
            match verdict {
                WhatIfVerdictKind::Passed => PushAction::AcceptPassed,
                WhatIfVerdictKind::Pending => PushAction::PreservePending,
                WhatIfVerdictKind::Empty | WhatIfVerdictKind::Failed => {
                    PushAction::DispatchWorkflow
                }
            }
        }

        /// Specification action for `try-reparent --collapse`.
        pub open spec fn spec_decide_collapse_action(
            verdict: WhatIfVerdictKind,
        ) -> CollapseAction {
            match verdict {
                WhatIfVerdictKind::Passed => CollapseAction::AcceptPassed,
                WhatIfVerdictKind::Pending => CollapseAction::WaitOnPending,
                WhatIfVerdictKind::Empty => CollapseAction::RequirePriorDispatch,
                WhatIfVerdictKind::Failed => CollapseAction::DeleteProbeAndFail,
            }
        }

        /// Decide the hosted what-if CI probe action for `--collapse`.
        ///
        /// Proves `Empty` and `Pending` never delete remote probes, `Failed` deletes with
        /// lease and fails closed, and `Passed` authorizes proceeding to Stage 3 RTI.
        #[inline]
        #[must_use]
        pub const fn decide_collapse_action(verdict: WhatIfVerdictKind) -> (out: CollapseAction)
            ensures
                out == spec_decide_collapse_action(verdict),
                (verdict == WhatIfVerdictKind::Empty || verdict == WhatIfVerdictKind::Pending)
                    ==> out != CollapseAction::DeleteProbeAndFail,
                (verdict == WhatIfVerdictKind::Failed)
                    ==> (out == CollapseAction::DeleteProbeAndFail),
                (verdict == WhatIfVerdictKind::Passed)
                    ==> (out == CollapseAction::AcceptPassed),
        {
            match verdict {
                WhatIfVerdictKind::Passed => CollapseAction::AcceptPassed,
                WhatIfVerdictKind::Pending => CollapseAction::WaitOnPending,
                WhatIfVerdictKind::Empty => CollapseAction::RequirePriorDispatch,
                WhatIfVerdictKind::Failed => CollapseAction::DeleteProbeAndFail,
            }
        }

        /// Specification selector for canonical parent branch tip resolution.
        pub open spec fn spec_resolve_parent_tip(relation: ParentTipRelation) -> ParentTipChoice {
            match relation {
                ParentTipRelation::LocalOnly
                | ParentTipRelation::Equal
                | ParentTipRelation::LocalAhead => ParentTipChoice::UseLocal,
                ParentTipRelation::RemoteOnly | ParentTipRelation::RemoteAhead => {
                    ParentTipChoice::UseRemote
                }
                ParentTipRelation::Diverged => ParentTipChoice::RejectDiverged,
            }
        }

        /// Select the canonical parent tip from the local-vs-remote ancestry relationship.
        #[inline]
        #[must_use]
        pub const fn resolve_parent_tip(relation: ParentTipRelation) -> (out: ParentTipChoice)
            ensures
                out == spec_resolve_parent_tip(relation),
                (relation == ParentTipRelation::RemoteAhead
                    || relation == ParentTipRelation::RemoteOnly)
                    ==> out == ParentTipChoice::UseRemote,
                (relation == ParentTipRelation::Diverged)
                    ==> out == ParentTipChoice::RejectDiverged,
                (relation == ParentTipRelation::LocalOnly
                    || relation == ParentTipRelation::Equal
                    || relation == ParentTipRelation::LocalAhead)
                    ==> out == ParentTipChoice::UseLocal,
        {
            match relation {
                ParentTipRelation::LocalOnly
                | ParentTipRelation::Equal
                | ParentTipRelation::LocalAhead => ParentTipChoice::UseLocal,
                ParentTipRelation::RemoteOnly | ParentTipRelation::RemoteAhead => {
                    ParentTipChoice::UseRemote
                }
                ParentTipRelation::Diverged => ParentTipChoice::RejectDiverged,
            }
        }

        /// Closed decision for how a check run relates to the active latest dispatch attempt.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum AttemptInclusion {
            /// Belongs to the active latest verified `workflow_dispatch` suite.
            LatestAttempt,
            /// Belongs to a superseded earlier verified `workflow_dispatch` suite.
            SupersededAttempt,
            /// Does not belong to the active verified `workflow_dispatch` suite.
            UnrelatedSuite,
        }

        /// Specification classifier deciding whether a check run belongs to the latest dispatch attempt.
        pub open spec fn spec_classify_suite_attempt(
            latest_dispatch_suite_id: Option<u64>,
            run_suite_id: Option<u64>,
            run_is_workflow_dispatch: bool,
        ) -> AttemptInclusion {
            match (latest_dispatch_suite_id, run_suite_id) {
                (Some(latest), Some(sid)) => {
                    if sid == latest {
                        AttemptInclusion::LatestAttempt
                    } else if run_is_workflow_dispatch && sid < latest {
                        AttemptInclusion::SupersededAttempt
                    } else {
                        AttemptInclusion::UnrelatedSuite
                    }
                }
                _ => AttemptInclusion::UnrelatedSuite,
            }
        }

        /// Classify a check run against the latest verified `workflow_dispatch` check-suite ID.
        ///
        /// Proves that only runs with `run_suite_id == Some(latest)` enter `LatestAttempt`,
        /// earlier `workflow_dispatch` suites (`sid < latest`) enter `SupersededAttempt`, and all
        /// other runs enter `UnrelatedSuite`.
        #[inline]
        #[must_use]
        pub const fn classify_suite_attempt(
            latest_dispatch_suite_id: Option<u64>,
            run_suite_id: Option<u64>,
            run_is_workflow_dispatch: bool,
        ) -> (out: AttemptInclusion)
            ensures
                out == spec_classify_suite_attempt(
                    latest_dispatch_suite_id,
                    run_suite_id,
                    run_is_workflow_dispatch,
                ),
                (latest_dispatch_suite_id matches Some(latest)
                    && run_suite_id matches Some(sid)
                    && sid == latest)
                    <==> (out == AttemptInclusion::LatestAttempt),
                (latest_dispatch_suite_id matches Some(latest)
                    && run_suite_id matches Some(sid)
                    && run_is_workflow_dispatch
                    && sid < latest)
                    <==> (out == AttemptInclusion::SupersededAttempt),
                (latest_dispatch_suite_id is None) ==> (out == AttemptInclusion::UnrelatedSuite),
        {
            match (latest_dispatch_suite_id, run_suite_id) {
                (Some(latest), Some(sid)) if sid == latest => AttemptInclusion::LatestAttempt,
                (Some(latest), Some(sid)) if run_is_workflow_dispatch && sid < latest => {
                    AttemptInclusion::SupersededAttempt
                }
                _ => AttemptInclusion::UnrelatedSuite,
            }
        }

        /// Closed progress state of the latest verified `workflow_dispatch` attempt.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum AttemptProgress {
            /// No verified `workflow_dispatch` attempt exists for the candidate SHA yet.
            NoDispatch,
            /// The latest verified `workflow_dispatch` attempt is queued or in progress.
            InProgress,
            /// The latest verified `workflow_dispatch` attempt completed with `success`.
            CompletedSuccess,
            /// The latest verified `workflow_dispatch` attempt completed without `success`.
            CompletedFailed,
        }

        /// Closed aggregate evidence state from relevant check runs for the active attempt.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum CheckEvidence {
            /// No relevant check runs were observed.
            NoneObserved,
            /// At least one relevant check run is still queued or in progress.
            AnyPending,
            /// No check run is pending and at least one relevant check run failed.
            AnyFailed,
            /// No check run is pending or failed, but required or gate evidence is missing.
            MissingRequired,
            /// All required checks and verification gate checks passed cleanly.
            CompletePassing,
        }

        /// Specification classifier turning active-attempt check tallies into [`CheckEvidence`].
        pub open spec fn spec_classify_check_evidence(
            pending_count: usize,
            failed_count: usize,
            missing_count: usize,
            passed_count: usize,
        ) -> CheckEvidence {
            if pending_count > 0 {
                CheckEvidence::AnyPending
            } else if failed_count > 0 {
                CheckEvidence::AnyFailed
            } else if missing_count > 0 {
                CheckEvidence::MissingRequired
            } else if passed_count > 0 {
                CheckEvidence::CompletePassing
            } else {
                CheckEvidence::NoneObserved
            }
        }

        /// Classify active-attempt check-run counts into [`CheckEvidence`].
        ///
        /// Proves `CompletePassing` holds if and only if zero checks are pending, failed,
        /// or missing and at least one check passed.
        #[inline]
        #[must_use]
        pub const fn classify_check_evidence(
            pending_count: usize,
            failed_count: usize,
            missing_count: usize,
            passed_count: usize,
        ) -> (out: CheckEvidence)
            ensures
                out == spec_classify_check_evidence(
                    pending_count,
                    failed_count,
                    missing_count,
                    passed_count,
                ),
                (out == CheckEvidence::CompletePassing)
                    <==> (pending_count == 0
                        && failed_count == 0
                        && missing_count == 0
                        && passed_count > 0),
                (pending_count > 0) ==> (out == CheckEvidence::AnyPending),
                (pending_count == 0 && failed_count > 0) ==> (out == CheckEvidence::AnyFailed),
                (pending_count == 0 && failed_count == 0 && missing_count > 0)
                    ==> (out == CheckEvidence::MissingRequired),
                (pending_count == 0 && failed_count == 0 && missing_count == 0 && passed_count == 0)
                    ==> (out == CheckEvidence::NoneObserved),
        {
            if pending_count > 0 {
                CheckEvidence::AnyPending
            } else if failed_count > 0 {
                CheckEvidence::AnyFailed
            } else if missing_count > 0 {
                CheckEvidence::MissingRequired
            } else if passed_count > 0 {
                CheckEvidence::CompletePassing
            } else {
                CheckEvidence::NoneObserved
            }
        }

        /// Specification verdict summary for attempt-scoped what-if CI evaluation.
        pub open spec fn spec_summarize_attempt_verdict(
            progress: AttemptProgress,
            evidence: CheckEvidence,
        ) -> WhatIfVerdictKind {
            match progress {
                AttemptProgress::NoDispatch => WhatIfVerdictKind::Empty,
                AttemptProgress::InProgress => WhatIfVerdictKind::Pending,
                AttemptProgress::CompletedFailed => WhatIfVerdictKind::Failed,
                AttemptProgress::CompletedSuccess => match evidence {
                    CheckEvidence::AnyPending
                    | CheckEvidence::MissingRequired
                    | CheckEvidence::NoneObserved => WhatIfVerdictKind::Pending,
                    CheckEvidence::AnyFailed => WhatIfVerdictKind::Failed,
                    CheckEvidence::CompletePassing => WhatIfVerdictKind::Passed,
                },
            }
        }

        /// Summarize latest-attempt workflow progress and check evidence into [`WhatIfVerdictKind`].
        ///
        /// Proves that `NoDispatch` always yields `Empty` (unrelated suites can never authorize
        /// `Passed` or stall dispatch), `Passed` requires both workflow completion with
        /// `CompletedSuccess` and `CompletePassing` check evidence from that latest attempt, an
        /// in-progress attempt is always `Pending`, and a failed/cancelled attempt is always
        /// `Failed`.
        #[inline]
        #[must_use]
        pub const fn summarize_attempt_verdict(
            progress: AttemptProgress,
            evidence: CheckEvidence,
        ) -> (out: WhatIfVerdictKind)
            ensures
                out == spec_summarize_attempt_verdict(progress, evidence),
                (progress == AttemptProgress::NoDispatch) ==> (out == WhatIfVerdictKind::Empty),
                (progress == AttemptProgress::InProgress) ==> (out == WhatIfVerdictKind::Pending),
                (progress == AttemptProgress::CompletedFailed)
                    ==> (out == WhatIfVerdictKind::Failed),
                (out == WhatIfVerdictKind::Passed)
                    ==> (progress == AttemptProgress::CompletedSuccess
                        && evidence == CheckEvidence::CompletePassing),
        {
            match progress {
                AttemptProgress::NoDispatch => WhatIfVerdictKind::Empty,
                AttemptProgress::InProgress => WhatIfVerdictKind::Pending,
                AttemptProgress::CompletedFailed => WhatIfVerdictKind::Failed,
                AttemptProgress::CompletedSuccess => match evidence {
                    CheckEvidence::AnyPending
                    | CheckEvidence::MissingRequired
                    | CheckEvidence::NoneObserved => WhatIfVerdictKind::Pending,
                    CheckEvidence::AnyFailed => WhatIfVerdictKind::Failed,
                    CheckEvidence::CompletePassing => WhatIfVerdictKind::Passed,
                },
            }
        }

        /// Closed failure classification for Stage 3 RTI and local branch promotion.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum CollapseFailureKind {
            /// Candidate commit failed verification (`cargo xtask rti` rejected the candidate).
            CandidateRejected,
            /// Local branch moved concurrently before CAS promotion.
            BranchMoved,
            /// Non-candidate infrastructure, Git, or I/O failure.
            Infrastructure,
        }

        /// Closed remote probe disposition after a collapse failure.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ProbeDisposition {
            /// Delete the rejected remote probe ref with a SHA-bound lease.
            DeleteWithLease,
            /// Preserve the passing remote probe ref for safe retry.
            PreserveProbe,
        }

        /// Specification disposition for remote probe cleanup on collapse failure.
        pub open spec fn spec_decide_probe_disposition(
            kind: CollapseFailureKind,
        ) -> ProbeDisposition {
            match kind {
                CollapseFailureKind::CandidateRejected => ProbeDisposition::DeleteWithLease,
                CollapseFailureKind::BranchMoved | CollapseFailureKind::Infrastructure => {
                    ProbeDisposition::PreserveProbe
                }
            }
        }

        /// Decide whether a remote probe ref should be deleted or preserved after collapse failure.
        ///
        /// Proves that `Infrastructure` and `BranchMoved` failures always preserve a green remote
        /// probe ref while `CandidateRejected` always deletes the probe ref with a lease.
        #[inline]
        #[must_use]
        pub const fn decide_probe_disposition(
            kind: CollapseFailureKind,
        ) -> (out: ProbeDisposition)
            ensures
                out == spec_decide_probe_disposition(kind),
                (kind == CollapseFailureKind::Infrastructure
                    || kind == CollapseFailureKind::BranchMoved)
                    ==> out == ProbeDisposition::PreserveProbe,
                (kind == CollapseFailureKind::CandidateRejected)
                    ==> out == ProbeDisposition::DeleteWithLease,
        {
            match kind {
                CollapseFailureKind::CandidateRejected => ProbeDisposition::DeleteWithLease,
                CollapseFailureKind::BranchMoved | CollapseFailureKind::Infrastructure => {
                    ProbeDisposition::PreserveProbe
                }
            }
        }
    }
}

pub use try_reparent_proofs::*;

/// Closed set of L4–L1 Work Strata used to group preferences and rubrics.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkStratum {
    /// Planning, prioritization, merge topology, authority order, and SDLC ratcheting.
    #[verin(wire = "L4 Governance")]
    L4Governance,
    /// Crate layering, injectable ports, supply-chain pinning, and repo tooling baseline.
    #[verin(wire = "L3 Architecture and Boundaries")]
    L3ArchitectureAndBoundaries,
    /// Domain types, formal laws, Gherkin specs, glossary terms, and independent oracles.
    #[verin(wire = "L2 Contracts and Data Models")]
    L2ContractsAndDataModels,
    /// Local code hygiene, test suites, coverage/RTI gates, lint discipline, and tactical fixes.
    #[verin(wire = "L1 Concrete Execution and Triage")]
    L1ConcreteExecutionAndTriage,
}

impl WorkStratum {
    /// Parse either the full stratum label (`L4 Governance`) or short code (`L4`).
    pub(crate) fn parse_flexible(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim().trim_matches(['`', '.']);
        if let Ok(exact) = Self::parse(trimmed) {
            return Ok(exact);
        }
        match trimmed.to_ascii_uppercase().as_str() {
            "L4" => Ok(Self::L4Governance),
            "L3" => Ok(Self::L3ArchitectureAndBoundaries),
            "L2" => Ok(Self::L2ContractsAndDataModels),
            "L1" => Ok(Self::L1ConcreteExecutionAndTriage),
            _ => Err(format!(
                "invalid Work Stratum `{trimmed}` (expected `L4`, `L3`, `L2`, `L1`, or full stratum label)"
            )),
        }
    }
}

/// Closed set of top-level hygiene checks executed directly by `xtask/src/main.rs::run_verify`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TopLevelVerifyCheck {
    /// Reject Python files, shebangs, and Python command invocations.
    #[verin(wire = "check_no_python")]
    NoPython,
    /// Verify `docs/verification.md` TCB manifest and Verus crate linkage parity.
    #[verin(wire = "check_tcb_manifest")]
    TcbManifest,
    /// Verify `#![forbid(unsafe_code)]`, zero `#[coverage(off)]`, and zero proof escapes.
    #[verin(wire = "check_rust_hygiene")]
    RustHygiene,
    /// Verify Tier 0 crate independence and zero harness vocabulary leakage.
    #[verin(wire = "check_tier0_isolation")]
    Tier0Isolation,
}

/// Closed set of mechanical SDLC ratchet checks executed by `xtask/src/verify_checks/mod.rs::run_all`.
mod ratchet_verify_check_set {
    #[verin::closed_set]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum RatchetVerifyCheck {
        /// Reject forbidden glossary synonyms within each architectural scope.
        #[verin(wire = "check_glossary_forbidden_synonyms")]
        GlossaryForbiddenSynonyms,
        /// Reject machine-specific personal filesystem paths.
        #[verin(wire = "check_no_personal_paths")]
        NoPersonalPaths,
        /// Enforce `mod tests` before `mod proptests`.
        #[verin(wire = "check_tests_before_proptests")]
        TestsBeforeProptests,
        /// Enforce out-of-line `./tests/` layout.
        #[verin(wire = "check_external_test_layout")]
        ExternalTestLayout,
        /// Enforce every `proptest!` block resides in `mod proptests`.
        #[verin(wire = "check_proptest_module_isolation")]
        ProptestModuleIsolation,
        /// Enforce public-API-only test imports outside the shrinking allowlist.
        #[verin(wire = "check_blackbox_unit_prop_imports")]
        BlackboxUnitPropImports,
        /// Enforce consistent `verus` feature forwarding across workspace dependencies.
        #[verin(wire = "check_verus_feature_forwarding")]
        VerusFeatureForwarding,
        /// Require crates using `verin` macros to enable Verus verification.
        #[verin(wire = "check_verin_crates_enable_verus")]
        VerinCratesEnableVerus,
        /// Reject `.unwrap_or_default()` on `EventLogStore::load_snapshot()`.
        #[verin(wire = "check_no_load_snapshot_unwrap_or_default")]
        NoLoadSnapshotUnwrapOrDefault,
        /// Reject local `.sort()` normalization on replay-confluence oracles.
        #[verin(wire = "check_no_oracle_fingerprint_sort")]
        NoOracleFingerprintSort,
        /// Verify `skills/` naming, frontmatter, index parity, and relative links.
        #[verin(wire = "check_skills_artifacts")]
        SkillsArtifacts,
        /// Verify 100% `@TAG` and `@DST` scenario parity in `spec/features/*.feature`.
        #[verin(wire = "check_gherkin_scenario_tag_parity")]
        GherkinScenarioTagParity,
        /// Reject Rust implementation leakage in Gherkin `.feature` steps.
        #[verin(wire = "check_gherkin_no_implementation_leakage")]
        GherkinNoImplementationLeakage,
        /// Require generic `JsonSchema` types to override `schema_id`.
        #[verin(wire = "check_generic_json_schema_id")]
        GenericJsonSchemaId,
        /// Verify GitHub Actions workflow pinning and `actions.lock` parity.
        #[verin(wire = "check_github_workflows_pinned")]
        GithubWorkflowsPinned,
        /// Verify identical `verin` git revision across workspace and `xtask` manifests/lockfiles.
        #[verin(wire = "check_verin_pin_parity")]
        VerinPinParity,
        /// Verify closed `PUBLIC_TRAIT_MANIFEST` and simulator port coverage.
        #[verin(wire = "check_port_parity")]
        PortParity,
        /// Verify `docs/architecture.md` crate and trait inventory parity.
        #[verin(wire = "check_architecture_doc_parity")]
        ArchitectureDocParity,
        /// Verify strictly downward workspace crate tier dependencies.
        #[verin(wire = "check_crate_tier_dependencies")]
        CrateTierDependencies,
        /// Confine direct concrete real-world port construction to composition roots.
        #[verin(wire = "check_composition_root_isolation")]
        CompositionRootIsolation,
        /// Verify every documented `cargo xtask <cmd>` matches a valid `TaskCommand`.
        #[verin(wire = "check_xtask_command_doc_parity")]
        XtaskCommandDocParity,
        /// Verify completed `plan.yaml` tasks have reachable commits and non-empty evidence.
        #[verin(wire = "check_plan_yaml_provenance")]
        PlanYamlProvenance,
        /// Enforce `plan.yaml` root/leaf port budget limits.
        #[verin(wire = "check_plan_yaml_port_budget")]
        PlanYamlPortBudget,
        /// Enforce structured constraint provenance across preferences, verify checks, and allowlists.
        #[verin(wire = "check_constraint_provenance")]
        ConstraintProvenance,
        /// Enforce 1:1 readable prose metadata across workspace lints, deny, ast-grep, and preferences.
        #[verin(wire = "check_preferences_union_provenance")]
        PreferencesUnionProvenance,
        /// Verify documented repository file paths resolve to existing files.
        #[verin(wire = "check_doc_repo_path_references")]
        DocRepoPathReferences,
        /// Enforce minimal fixed-width and `NonZero*` backing types on `#[verin::domain]`.
        #[verin(wire = "check_verin_domain_backing")]
        VerinDomainBacking,
        /// Verify the reviewed snapshot of exported Verus postconditions.
        #[verin(wire = "check_ensures_clauses")]
        EnsuresSnapshot,
    }
}

pub use ratchet_verify_check_set::RatchetVerifyCheck;

mod verify_check {
    /// Closed set of all mechanical checks runnable via `cargo xtask verify --check <NAME>`.
    #[verin::closed_set]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum VerifyCheck {
        /// Reject Python files, shebangs, and Python command invocations.
        #[verin(wire = "check_no_python")]
        NoPython,
        /// Verify `docs/verification.md` TCB manifest and Verus crate linkage parity.
        #[verin(wire = "check_tcb_manifest")]
        TcbManifest,
        /// Verify `#![forbid(unsafe_code)]`, zero `#[coverage(off)]`, and zero proof escapes.
        #[verin(wire = "check_rust_hygiene")]
        RustHygiene,
        /// Verify Tier 0 crate independence and zero harness vocabulary leakage.
        #[verin(wire = "check_tier0_isolation")]
        Tier0Isolation,
        /// Reject forbidden glossary synonyms within each architectural scope.
        #[verin(wire = "check_glossary_forbidden_synonyms")]
        GlossaryForbiddenSynonyms,
        /// Reject machine-specific personal filesystem paths.
        #[verin(wire = "check_no_personal_paths")]
        NoPersonalPaths,
        /// Enforce `mod tests` before `mod proptests`.
        #[verin(wire = "check_tests_before_proptests")]
        TestsBeforeProptests,
        /// Enforce out-of-line `./tests/` layout.
        #[verin(wire = "check_external_test_layout")]
        ExternalTestLayout,
        /// Enforce every `proptest!` block resides in `mod proptests`.
        #[verin(wire = "check_proptest_module_isolation")]
        ProptestModuleIsolation,
        /// Enforce public-API-only test imports outside the shrinking allowlist.
        #[verin(wire = "check_blackbox_unit_prop_imports")]
        BlackboxUnitPropImports,
        /// Enforce consistent `verus` feature forwarding across workspace dependencies.
        #[verin(wire = "check_verus_feature_forwarding")]
        VerusFeatureForwarding,
        /// Require crates using `verin` macros to enable Verus verification.
        #[verin(wire = "check_verin_crates_enable_verus")]
        VerinCratesEnableVerus,
        /// Reject `.unwrap_or_default()` on `EventLogStore::load_snapshot()`.
        #[verin(wire = "check_no_load_snapshot_unwrap_or_default")]
        NoLoadSnapshotUnwrapOrDefault,
        /// Reject local `.sort()` normalization on replay-confluence oracles.
        #[verin(wire = "check_no_oracle_fingerprint_sort")]
        NoOracleFingerprintSort,
        /// Verify `skills/` naming, frontmatter, index parity, and relative links.
        #[verin(wire = "check_skills_artifacts")]
        SkillsArtifacts,
        /// Verify 100% `@TAG` and `@DST` scenario parity in `spec/features/*.feature`.
        #[verin(wire = "check_gherkin_scenario_tag_parity")]
        GherkinScenarioTagParity,
        /// Reject Rust implementation leakage in Gherkin `.feature` steps.
        #[verin(wire = "check_gherkin_no_implementation_leakage")]
        GherkinNoImplementationLeakage,
        /// Require generic `JsonSchema` types to override `schema_id`.
        #[verin(wire = "check_generic_json_schema_id")]
        GenericJsonSchemaId,
        /// Verify GitHub Actions workflow pinning and `actions.lock` parity.
        #[verin(wire = "check_github_workflows_pinned")]
        GithubWorkflowsPinned,
        /// Verify identical `verin` git revision across workspace and `xtask` manifests/lockfiles.
        #[verin(wire = "check_verin_pin_parity")]
        VerinPinParity,
        /// Verify closed `PUBLIC_TRAIT_MANIFEST` and simulator port coverage.
        #[verin(wire = "check_port_parity")]
        PortParity,
        /// Verify `docs/architecture.md` crate and trait inventory parity.
        #[verin(wire = "check_architecture_doc_parity")]
        ArchitectureDocParity,
        /// Verify strictly downward workspace crate tier dependencies.
        #[verin(wire = "check_crate_tier_dependencies")]
        CrateTierDependencies,
        /// Confine direct concrete real-world port construction to composition roots.
        #[verin(wire = "check_composition_root_isolation")]
        CompositionRootIsolation,
        /// Verify every documented `cargo xtask <cmd>` matches a valid `TaskCommand`.
        #[verin(wire = "check_xtask_command_doc_parity")]
        XtaskCommandDocParity,
        /// Verify completed `plan.yaml` tasks have reachable commits and non-empty evidence.
        #[verin(wire = "check_plan_yaml_provenance")]
        PlanYamlProvenance,
        /// Enforce `plan.yaml` root/leaf port budget limits.
        #[verin(wire = "check_plan_yaml_port_budget")]
        PlanYamlPortBudget,
        /// Enforce structured constraint provenance across preferences, verify checks, and allowlists.
        #[verin(wire = "check_constraint_provenance")]
        ConstraintProvenance,
        /// Enforce 1:1 readable prose metadata across workspace lints, deny, ast-grep, and preferences.
        #[verin(wire = "check_preferences_union_provenance")]
        PreferencesUnionProvenance,
        /// Verify documented repository file paths resolve to existing files.
        #[verin(wire = "check_doc_repo_path_references")]
        DocRepoPathReferences,
        /// Enforce minimal fixed-width and `NonZero*` backing types on `#[verin::domain]`.
        #[verin(wire = "check_verin_domain_backing")]
        VerinDomainBacking,
        /// Verify the reviewed snapshot of exported Verus postconditions.
        #[verin(wire = "check_ensures_clauses")]
        EnsuresSnapshot,
    }
}

pub use verify_check::VerifyCheck;

mod gate_timeout {
    use std::num::NonZeroU16;

    /// Bounded wall-clock timeout in seconds (`1..=14_400`) for subprocess gates
    /// spawned by `xtask`.
    ///
    /// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
    /// `Option<GateTimeoutSecs>` carries zero size overhead.
    #[verin::domain(1..=14_400)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct GateTimeoutSecs(NonZeroU16);

    const _: () =
        assert!(std::mem::size_of::<Option<GateTimeoutSecs>>() == std::mem::size_of::<u16>());

    impl GateTimeoutSecs {
        /// Convert this timeout to a [`std::time::Duration`].
        #[inline]
        #[must_use]
        pub const fn as_duration(self) -> std::time::Duration {
            std::time::Duration::from_millis(self.as_millis())
        }
    }

    /// Closed set of `xtask` subprocess gate classes, each bound to an explicit
    /// wall-clock timeout (about twice its worst case).
    #[verin::closed_set]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum GateKind {
        /// Formatting check (`cargo fmt --check`, 60s).
        #[verin(wire = "fmt-check")]
        FmtCheck,
        /// Markdown lint (`mado check .`, 60s).
        #[verin(wire = "docs")]
        Docs,
        /// Fast local repository helpers (`git`, `cargo metadata`, `cargo clean -p`, `verus --version`, `ast-grep`, 120s).
        #[verin(wire = "local-helper")]
        LocalHelper,
        /// Bounded GitHub CLI calls inside `ci-fail-fast` watchers (30s, keeping Layer 3 and Layer 2 strictly inside the 8-minute watcher budget).
        #[verin(wire = "fail-fast-helper")]
        FailFastHelper,
        /// Supply-chain audit (`cargo deny check`, 180s).
        #[verin(wire = "deny")]
        Deny,
        /// Network-facing Git/GitHub CLI helpers (`pr`, 300s).
        #[verin(wire = "network-helper")]
        NetworkHelper,
        /// Rustdoc build (`cargo doc --no-deps --workspace`, 600s).
        #[verin(wire = "doc-build")]
        DocBuild,
        /// Workspace and feature-isolated `cargo check` (900s).
        #[verin(wire = "check")]
        Check,
        /// Workspace and `xtask` Clippy lints (900s).
        #[verin(wire = "lint")]
        Lint,
        /// Workspace, doctest, and `xtask` test suites (900s).
        #[verin(wire = "test")]
        Test,
        /// Instrumented `cargo llvm-cov` clean, test, and report steps (`1_800s`).
        #[verin(wire = "coverage")]
        Coverage,
        /// Formal verification via `cargo-verus` (`1_800s`).
        #[verin(wire = "verus")]
        Verus,
        /// Opt-in DST deep-sweep, DST coverage, and DST canary runs (`3_600s`).
        #[verin(wire = "dst")]
        Dst,
        /// Opt-in diff-scoped or workspace mutation testing (`rti`, `cargo mutants`, `try-reparent --collapse`, `14_400s`).
        #[verin(wire = "mutation")]
        Mutation,
    }

    verin::verus! {
        /// Minimum permitted subprocess gate timeout in seconds (`1`).
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain bound exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const MIN_GATE_TIMEOUT_SECS: u16 = 1;

        /// Maximum permitted subprocess gate timeout in seconds (`14_400`, 4 hours).
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain bound exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const MAX_GATE_TIMEOUT_SECS: u16 = 14_400;

        /// GitHub Actions watcher job wall-clock timeout in minutes (`8`, or 480 seconds).
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified watcher budget constant mirrored by CI workflow timeout-minutes"
            )
        )]
        pub const WATCHER_TIMEOUT_MINUTES: u16 = 8;

        /// Conservative reserve in seconds for a cold cache-free `xtask` build (`180`).
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified watcher budget reserve used by budget proofs"
            )
        )]
        pub const WATCHER_COLD_BUILD_RESERVE_SECS: u32 = 180;

        /// GNU `timeout -k` SIGKILL escalation grace period in seconds (`10`).
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified watcher kill-escalation grace constant mirrored by CI workflow"
            )
        )]
        pub const WATCHER_TIMEOUT_KILL_GRACE_SECS: u32 = 10;

        /// Per-command timeout in seconds for fail-fast helper invocations (`30`).
        pub const FAIL_FAST_HELPER_TIMEOUT_SECS: u16 = 30;

        /// Per-command timeout in milliseconds for fail-fast helper invocations (`30_000`).
        pub const FAIL_FAST_HELPER_TIMEOUT_MS: u64 = 30_000;

        /// Aggregate wall-clock deadline in seconds for Layer 3 dependent cancellation (`120`).
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified Layer 3 budget constant in seconds matched against millisecond budget"
            )
        )]
        pub const LAYER3_AGGREGATE_BUDGET_SECS: u16 = 120;

        /// Aggregate wall-clock deadline in milliseconds for Layer 3 dependent cancellation (`120_000`).
        pub const LAYER3_AGGREGATE_BUDGET_MS: u64 = 120_000;

        impl GateTimeoutSecs {
            /// Return the underlying timeout in seconds (`1..=14_400`).
            #[inline]
            #[must_use]
            pub const fn as_u16(self) -> (out: u16)
                ensures
                    out == self@,
                    MIN_GATE_TIMEOUT_SECS <= out && out <= MAX_GATE_TIMEOUT_SECS,
            {
                self.as_inner().get()
            }

            /// Construct a [`GateTimeoutSecs`] from a raw `u16` in `1..=14_400`.
            #[inline]
            #[must_use]
            #[cfg_attr(
                not(test),
                expect(
                    dead_code,
                    reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
                )
            )]
            pub fn from_u16(raw: u16) -> (out: Option<Self>)
                ensures
                    (MIN_GATE_TIMEOUT_SECS <= raw && raw <= MAX_GATE_TIMEOUT_SECS) <==> out is Some,
                    out matches Some(val) ==> val@ == raw,
            {
                let nz = NonZeroU16::new(raw)?;
                Self::try_new(nz).ok()
            }

            /// Return the timeout in milliseconds (`1_000..=14_400_000`).
            #[inline]
            #[must_use]
            pub const fn as_millis(self) -> (out: u64)
                ensures
                    out == (self@ as u64) * 1_000,
                    out >= 1_000,
                    out <= (MAX_GATE_TIMEOUT_SECS as u64) * 1_000,
            {
                (self.as_u16() as u64) * 1_000
            }
        }

        impl GateKind {
            /// Specification timeout in seconds for each subprocess gate class (about twice its worst case).
            pub open spec fn spec_timeout_secs(self) -> u16 {
                match self {
                    GateKind::FailFastHelper => FAIL_FAST_HELPER_TIMEOUT_SECS,
                    GateKind::FmtCheck => 60,
                    GateKind::Docs => 60,
                    GateKind::LocalHelper => 120,
                    GateKind::Deny => 180,
                    GateKind::NetworkHelper => 300,
                    GateKind::DocBuild => 600,
                    GateKind::Check => 900,
                    GateKind::Lint => 900,
                    GateKind::Test => 900,
                    GateKind::Coverage => 1_800,
                    GateKind::Verus => 1_800,
                    GateKind::Dst => 3_600,
                    GateKind::Mutation => 14_400,
                }
            }

            /// Return the bounded [`GateTimeoutSecs`] for this gate class.
            #[inline]
            #[must_use]
            pub const fn timeout(self) -> (out: GateTimeoutSecs)
                ensures
                    out@ == self.spec_timeout_secs(),
                    MIN_GATE_TIMEOUT_SECS <= out@ && out@ <= MAX_GATE_TIMEOUT_SECS,
            {
                match self {
                    Self::FailFastHelper => {
                        GateTimeoutSecs::const_new::<FAIL_FAST_HELPER_TIMEOUT_SECS>()
                    }
                    Self::FmtCheck | Self::Docs => GateTimeoutSecs::const_new::<60>(),
                    Self::LocalHelper => GateTimeoutSecs::const_new::<120>(),
                    Self::Deny => GateTimeoutSecs::const_new::<180>(),
                    Self::NetworkHelper => GateTimeoutSecs::const_new::<300>(),
                    Self::DocBuild => GateTimeoutSecs::const_new::<600>(),
                    Self::Check | Self::Lint | Self::Test => GateTimeoutSecs::const_new::<900>(),
                    Self::Coverage | Self::Verus => GateTimeoutSecs::const_new::<1_800>(),
                    Self::Dst => GateTimeoutSecs::const_new::<3_600>(),
                    Self::Mutation => GateTimeoutSecs::const_new::<14_400>(),
                }
            }
        }

        /// Prove that every [`GateKind`] timeout lies strictly within [`GateTimeoutSecs`] bounds.
        pub proof fn lemma_all_gate_timeouts_bounded(kind: GateKind)
            ensures
                MIN_GATE_TIMEOUT_SECS <= kind.spec_timeout_secs(),
                kind.spec_timeout_secs() <= MAX_GATE_TIMEOUT_SECS,
        {
        }

        /// Prove that millisecond and second constants agree, and that a
        /// bounded cold `xtask` build with kill escalation, clamped Layer 3
        /// aggregate deadline, Layer 2 probe and self-cancel, and bounded shell
        /// fallback with kill escalation all fit strictly inside the 8-minute
        /// watcher `timeout-minutes` budget.
        pub proof fn lemma_fail_fast_helper_timeout_within_watcher_budget()
            ensures
                GateKind::FailFastHelper.spec_timeout_secs() == FAIL_FAST_HELPER_TIMEOUT_SECS,
                FAIL_FAST_HELPER_TIMEOUT_MS == (FAIL_FAST_HELPER_TIMEOUT_SECS as u64) * 1_000,
                LAYER3_AGGREGATE_BUDGET_MS == (LAYER3_AGGREGATE_BUDGET_SECS as u64) * 1_000,
                WATCHER_COLD_BUILD_RESERVE_SECS
                    + WATCHER_TIMEOUT_KILL_GRACE_SECS
                    + (LAYER3_AGGREGATE_BUDGET_SECS as u32)
                    + (GateKind::FailFastHelper.spec_timeout_secs() as u32) * 2
                    + (GateKind::FailFastHelper.spec_timeout_secs() as u32)
                    + WATCHER_TIMEOUT_KILL_GRACE_SECS
                    <= (WATCHER_TIMEOUT_MINUTES as u32) * 60,
        {
        }
    }
}

pub use gate_timeout::{FAIL_FAST_HELPER_TIMEOUT_MS, GateKind, LAYER3_AGGREGATE_BUDGET_MS};
#[cfg(test)]
pub use gate_timeout::{
    FAIL_FAST_HELPER_TIMEOUT_SECS, GateTimeoutSecs, LAYER3_AGGREGATE_BUDGET_SECS,
    MAX_GATE_TIMEOUT_SECS, MIN_GATE_TIMEOUT_SECS, WATCHER_COLD_BUILD_RESERVE_SECS,
    WATCHER_TIMEOUT_KILL_GRACE_SECS, WATCHER_TIMEOUT_MINUTES,
};

verin::verus! {
    impl AxisCounts {
        /// Specification predicate enforcing exact axis accounting (`covered + notcovered == count`).
        pub open spec fn spec_counts(count: u64, covered: u64, notcovered: u64) -> bool {
            (covered as int) + (notcovered as int) == (count as int)
        }

        /// Executable accounting predicate matching [`Self::spec_counts`].
        #[inline]
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::check passes model fields by shared reference"
        )]
        const fn check_counts(count: &u64, covered: &u64, notcovered: &u64) -> (out: bool)
            ensures
                out == Self::spec_counts(*count, *covered, *notcovered),
        {
            match covered.checked_add(*notcovered) {
                Some(sum) => sum == *count,
                None => false,
            }
        }

        /// Specification predicate: `true` when at least one item is instrumented (`count > 0`).
        pub open spec fn spec_is_non_vacuous(self) -> bool {
            self.spec_count() > 0
        }

        /// Specification predicate: `true` when at least one instrumented item is uncovered.
        pub open spec fn spec_has_misses(self) -> bool {
            self.spec_notcovered() > 0
        }

        /// Specification predicate: `true` when non-vacuous with zero uncovered items.
        pub open spec fn spec_passes_strict(self) -> bool {
            self.spec_count() > 0 && self.spec_notcovered() == 0
        }

        /// Construct an all-zero [`AxisCounts`] (`count = 0, covered = 0, notcovered = 0`).
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves AxisCounts::try_new(0, 0, 0) is Ok"
        )]
        pub fn zero() -> (out: Self)
            ensures
                out.spec_count() == 0,
                out.spec_covered() == 0,
                out.spec_notcovered() == 0,
        {
            Self::try_new(0, 0, 0).unwrap()
        }

        /// Construct [`AxisCounts`] from `(count, covered)`, deriving `notcovered = count - covered`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves covered + (count - covered) == count when covered <= count"
        )]
        pub(crate) fn from_count_and_covered(count: u64, covered: u64) -> (out: Option<Self>)
            ensures
                match out {
                    Some(axis) => {
                        covered <= count
                            && axis.spec_count() == count
                            && axis.spec_covered() == covered
                            && axis.spec_notcovered() == (count - covered) as u64
                    }
                    None => covered > count,
                },
        {
            if covered <= count {
                Some(Self::try_new(count, covered, count - covered).unwrap())
            } else {
                None
            }
        }

        /// Construct [`AxisCounts`] from `(count, missed)`, deriving `covered = count - missed`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves (count - missed) + missed == count when missed <= count"
        )]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub(crate) fn from_count_and_missed(count: u64, missed: u64) -> (out: Option<Self>)
            ensures
                match out {
                    Some(axis) => {
                        missed <= count
                            && axis.spec_count() == count
                            && axis.spec_covered() == (count - missed) as u64
                            && axis.spec_notcovered() == missed
                    }
                    None => missed > count,
                },
        {
            if missed <= count {
                Some(Self::try_new(count, count - missed, missed).unwrap())
            } else {
                None
            }
        }

        /// Return the total instrumented count.
        #[inline]
        #[must_use]
        pub const fn total_count(self) -> (out: u64)
            ensures
                out == self.spec_count(),
        {
            self.count
        }

        /// Return the covered item count.
        #[inline]
        #[must_use]
        pub const fn covered_count(self) -> (out: u64)
            ensures
                out == self.spec_covered(),
                out <= self.spec_count(),
        {
            proof {
                use_type_invariant(&self);
            }
            self.covered
        }

        /// Return the missed (`notcovered`) item count.
        #[inline]
        #[must_use]
        pub const fn missed_count(self) -> (out: u64)
            ensures
                out == self.spec_notcovered(),
                out <= self.spec_count(),
                (self.spec_covered() as int) + (out as int) == (self.spec_count() as int),
        {
            proof {
                use_type_invariant(&self);
            }
            self.notcovered
        }

        /// Return `true` when at least one item is instrumented (`count > 0`).
        #[inline]
        #[must_use]
        pub const fn is_non_vacuous(self) -> (out: bool)
            ensures
                out == self.spec_is_non_vacuous(),
        {
            self.count > 0
        }

        /// Return `true` when at least one item is missed (`notcovered > 0`).
        #[inline]
        #[must_use]
        pub const fn has_misses(self) -> (out: bool)
            ensures
                out == self.spec_has_misses(),
        {
            self.notcovered > 0
        }

        /// Return `true` when this axis is non-vacuous and has zero missed items.
        #[inline]
        #[must_use]
        pub const fn passes_strict(self) -> (out: bool)
            ensures
                out == self.spec_passes_strict(),
                out ==> (self.spec_count() > 0 && self.spec_covered() == self.spec_count()),
        {
            proof {
                use_type_invariant(&self);
            }
            self.count > 0 && self.notcovered == 0
        }

        /// Checked component-wise sum preserving `covered + notcovered == count`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves sum of valid AxisCounts preserves covered + notcovered == count"
        )]
        #[expect(
            clippy::manual_map,
            reason = "explicit match avoids Option::map closure specs in Verus"
        )]
        pub fn checked_add(self, other: Self) -> (out: Option<Self>)
            ensures
                match out {
                    Some(sum) => {
                        (self.spec_count() as int) + (other.spec_count() as int) <= u64::MAX as int
                            && sum.spec_count() == (self.spec_count() + other.spec_count()) as u64
                            && sum.spec_covered() == (self.spec_covered() + other.spec_covered()) as u64
                            && sum.spec_notcovered()
                                == (self.spec_notcovered() + other.spec_notcovered()) as u64
                    }
                    None => {
                        (self.spec_count() as int) + (other.spec_count() as int) > u64::MAX as int
                    }
                },
        {
            proof {
                use_type_invariant(&self);
                use_type_invariant(&other);
            }
            match self.count.checked_add(other.count) {
                Some(count) => Some(
                    Self::try_new(
                        count,
                        self.covered + other.covered,
                        self.notcovered + other.notcovered,
                    )
                    .unwrap(),
                ),
                None => None,
            }
        }
    }

    impl CoverageTotals {
        /// Specification predicate: `true` when every axis has at least one instrumented item.
        pub open spec fn spec_is_non_vacuous(self) -> bool {
            self.spec_regions().spec_is_non_vacuous()
                && self.spec_functions().spec_is_non_vacuous()
                && self.spec_lines().spec_is_non_vacuous()
                && self.spec_branches().spec_is_non_vacuous()
        }

        /// Specification predicate: `true` when any axis has at least one missed item.
        pub open spec fn spec_has_misses(self) -> bool {
            self.spec_regions().spec_has_misses()
                || self.spec_functions().spec_has_misses()
                || self.spec_lines().spec_has_misses()
                || self.spec_branches().spec_has_misses()
        }

        /// Specification predicate: `true` when every axis passes strict zero-miss gating.
        pub open spec fn spec_passes_strict(self) -> bool {
            self.spec_regions().spec_passes_strict()
                && self.spec_functions().spec_passes_strict()
                && self.spec_lines().spec_passes_strict()
                && self.spec_branches().spec_passes_strict()
        }

        /// Construct an all-zero [`CoverageTotals`].
        #[inline]
        #[must_use]
        pub fn zero() -> (out: Self)
            ensures
                out.spec_regions().spec_count() == 0,
                out.spec_functions().spec_count() == 0,
                out.spec_lines().spec_count() == 0,
                out.spec_branches().spec_count() == 0,
        {
            Self::new(
                AxisCounts::zero(),
                AxisCounts::zero(),
                AxisCounts::zero(),
                AxisCounts::zero(),
            )
        }

        /// Return the [`AxisCounts`] for the requested [`CoverageAxis`].
        #[inline]
        #[must_use]
        pub const fn axis(self, kind: CoverageAxis) -> (out: AxisCounts)
            ensures
                match kind {
                    CoverageAxis::Regions => out == self.spec_regions(),
                    CoverageAxis::Functions => out == self.spec_functions(),
                    CoverageAxis::Lines => out == self.spec_lines(),
                    CoverageAxis::Branches => out == self.spec_branches(),
                },
        {
            match kind {
                CoverageAxis::Regions => self.regions,
                CoverageAxis::Functions => self.functions,
                CoverageAxis::Lines => self.lines,
                CoverageAxis::Branches => self.branches,
            }
        }

        /// Return `true` when all four axes have at least one instrumented item.
        #[inline]
        #[must_use]
        pub const fn is_non_vacuous(self) -> (out: bool)
            ensures
                out == self.spec_is_non_vacuous(),
        {
            self.regions.is_non_vacuous()
                && self.functions.is_non_vacuous()
                && self.lines.is_non_vacuous()
                && self.branches.is_non_vacuous()
        }

        /// Return `true` when any axis has at least one missed item.
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn has_misses(self) -> (out: bool)
            ensures
                out == self.spec_has_misses(),
        {
            self.regions.has_misses()
                || self.functions.has_misses()
                || self.lines.has_misses()
                || self.branches.has_misses()
        }

        /// Return `true` when all four axes are non-vacuous and have zero missed items.
        #[inline]
        #[must_use]
        pub const fn passes_strict(self) -> (out: bool)
            ensures
                out == self.spec_passes_strict(),
                out <==> (self.spec_is_non_vacuous() && !self.spec_has_misses()),
        {
            self.regions.passes_strict()
                && self.functions.passes_strict()
                && self.lines.passes_strict()
                && self.branches.passes_strict()
        }

        /// Checked component-wise sum across all four coverage axes.
        #[inline]
        #[must_use]
        pub fn checked_add(self, other: Self) -> (out: Option<Self>)
            ensures
                match out {
                    Some(sum) => {
                        sum.spec_regions().spec_count()
                            == (self.spec_regions().spec_count()
                                + other.spec_regions().spec_count()) as u64
                            && sum.spec_functions().spec_count()
                                == (self.spec_functions().spec_count()
                                    + other.spec_functions().spec_count()) as u64
                            && sum.spec_lines().spec_count()
                                == (self.spec_lines().spec_count()
                                    + other.spec_lines().spec_count()) as u64
                            && sum.spec_branches().spec_count()
                                == (self.spec_branches().spec_count()
                                    + other.spec_branches().spec_count()) as u64
                    }
                    None => {
                        (self.spec_regions().spec_count() as int)
                            + (other.spec_regions().spec_count() as int) > u64::MAX as int
                            || (self.spec_functions().spec_count() as int)
                                + (other.spec_functions().spec_count() as int) > u64::MAX as int
                            || (self.spec_lines().spec_count() as int)
                                + (other.spec_lines().spec_count() as int) > u64::MAX as int
                            || (self.spec_branches().spec_count() as int)
                                + (other.spec_branches().spec_count() as int) > u64::MAX as int
                    }
                },
        {
            match (
                self.regions.checked_add(other.regions),
                self.functions.checked_add(other.functions),
                self.lines.checked_add(other.lines),
                self.branches.checked_add(other.branches),
            ) {
                (Some(regions), Some(functions), Some(lines), Some(branches)) => {
                    Some(Self::new(regions, functions, lines, branches))
                }
                _ => None,
            }
        }
    }

    impl CoverageFloor {
        /// Specification helper returning the max-allowed missed count for `kind`.
        pub open spec fn spec_axis_limit(self, kind: CoverageAxis) -> u64 {
            match kind {
                CoverageAxis::Regions => self.spec_max_missed_regions(),
                CoverageAxis::Functions => self.spec_max_missed_functions(),
                CoverageAxis::Lines => self.spec_max_missed_lines(),
                CoverageAxis::Branches => self.spec_max_missed_branches(),
            }
        }

        /// Specification predicate: `true` when `axis` misses exceed this floor's limit for `kind`.
        pub open spec fn spec_exceeds(self, kind: CoverageAxis, axis: AxisCounts) -> bool {
            axis.spec_notcovered() > self.spec_axis_limit(kind)
        }

        /// Specification predicate: `true` when `totals` is non-vacuous and no axis exceeds its floor limit.
        pub open spec fn spec_passes_floor(self, totals: CoverageTotals) -> bool {
            totals.spec_is_non_vacuous()
                && !self.spec_exceeds(CoverageAxis::Regions, totals.spec_regions())
                && !self.spec_exceeds(CoverageAxis::Functions, totals.spec_functions())
                && !self.spec_exceeds(CoverageAxis::Lines, totals.spec_lines())
                && !self.spec_exceeds(CoverageAxis::Branches, totals.spec_branches())
        }

        /// Specification predicate: `true` when `totals` passes this floor and strictly
        /// improves below the floor on at least one axis.
        pub open spec fn spec_can_ratchet(self, totals: CoverageTotals) -> bool {
            self.spec_passes_floor(totals)
                && (totals.spec_regions().spec_notcovered() < self.spec_max_missed_regions()
                    || totals.spec_functions().spec_notcovered() < self.spec_max_missed_functions()
                    || totals.spec_lines().spec_notcovered() < self.spec_max_missed_lines()
                    || totals.spec_branches().spec_notcovered() < self.spec_max_missed_branches())
        }

        /// Construct a [`CoverageFloor`] from explicit per-axis missed-count limits.
        #[inline]
        #[must_use]
        pub const fn from_limits(
            max_missed_regions: u64,
            max_missed_functions: u64,
            max_missed_lines: u64,
            max_missed_branches: u64,
        ) -> (out: Self)
            ensures
                out.spec_max_missed_regions() == max_missed_regions,
                out.spec_max_missed_functions() == max_missed_functions,
                out.spec_max_missed_lines() == max_missed_lines,
                out.spec_max_missed_branches() == max_missed_branches,
        {
            Self::new(
                max_missed_regions,
                max_missed_functions,
                max_missed_lines,
                max_missed_branches,
            )
        }

        /// Return the maximum allowed missed count for `kind`.
        #[inline]
        #[must_use]
        pub const fn axis_limit(self, kind: CoverageAxis) -> (out: u64)
            ensures
                out == self.spec_axis_limit(kind),
        {
            match kind {
                CoverageAxis::Regions => self.max_missed_regions,
                CoverageAxis::Functions => self.max_missed_functions,
                CoverageAxis::Lines => self.max_missed_lines,
                CoverageAxis::Branches => self.max_missed_branches,
            }
        }

        /// Return `true` when `axis` misses exceed the floor limit for `kind`.
        #[inline]
        #[must_use]
        pub const fn exceeds(self, kind: CoverageAxis, axis: AxisCounts) -> (out: bool)
            ensures
                out == self.spec_exceeds(kind, axis),
                out <==> axis.spec_notcovered() > self.spec_axis_limit(kind),
        {
            axis.missed_count() > self.axis_limit(kind)
        }

        /// Return `true` when `totals` is non-vacuous and every axis stays at or below its floor limit.
        #[inline]
        #[must_use]
        pub const fn passes_floor(self, totals: CoverageTotals) -> (out: bool)
            ensures
                out == self.spec_passes_floor(totals),
                totals.spec_passes_strict() ==> out,
        {
            totals.is_non_vacuous()
                && !self.exceeds(CoverageAxis::Regions, totals.axis(CoverageAxis::Regions))
                && !self.exceeds(CoverageAxis::Functions, totals.axis(CoverageAxis::Functions))
                && !self.exceeds(CoverageAxis::Lines, totals.axis(CoverageAxis::Lines))
                && !self.exceeds(CoverageAxis::Branches, totals.axis(CoverageAxis::Branches))
        }

        /// Return `true` when `totals` passes this floor and strictly improves below
        /// at least one axis limit (indicating the floor can be ratcheted down).
        #[inline]
        #[must_use]
        pub const fn can_ratchet(self, totals: CoverageTotals) -> (out: bool)
            ensures
                out == self.spec_can_ratchet(totals),
                out ==> self.spec_passes_floor(totals),
        {
            self.passes_floor(totals)
                && (totals.axis(CoverageAxis::Regions).missed_count() < self.max_missed_regions
                    || totals.axis(CoverageAxis::Functions).missed_count() < self.max_missed_functions
                    || totals.axis(CoverageAxis::Lines).missed_count() < self.max_missed_lines
                    || totals.axis(CoverageAxis::Branches).missed_count() < self.max_missed_branches)
        }
    }

    impl CoverageSlackCap {
        /// Specification helper returning the max-allowed slack for `kind`.
        pub open spec fn spec_axis_cap(self, kind: CoverageAxis) -> u64 {
            match kind {
                CoverageAxis::Regions => self.spec_max_regions_slack(),
                CoverageAxis::Functions => self.spec_max_functions_slack(),
                CoverageAxis::Lines => self.spec_max_lines_slack(),
                CoverageAxis::Branches => self.spec_max_branches_slack(),
            }
        }

        /// Specification predicate: `true` when `axis` passes `floor` on `kind`
        /// but drops strictly more than this slack cap below the floor limit.
        pub open spec fn spec_exceeds_slack(
            self,
            floor: CoverageFloor,
            kind: CoverageAxis,
            axis: AxisCounts,
        ) -> bool {
            let limit = floor.spec_axis_limit(kind) as int;
            let missed = axis.spec_notcovered() as int;
            missed <= limit && limit - missed > self.spec_axis_cap(kind) as int
        }

        /// Specification predicate: `true` when `totals` passes `floor` and no
        /// axis exceeds its bounded slack cap below `floor`.
        pub open spec fn spec_within_slack(
            self,
            floor: CoverageFloor,
            totals: CoverageTotals,
        ) -> bool {
            floor.spec_passes_floor(totals)
                && !self.spec_exceeds_slack(floor, CoverageAxis::Regions, totals.spec_regions())
                && !self.spec_exceeds_slack(floor, CoverageAxis::Functions, totals.spec_functions())
                && !self.spec_exceeds_slack(floor, CoverageAxis::Lines, totals.spec_lines())
                && !self.spec_exceeds_slack(floor, CoverageAxis::Branches, totals.spec_branches())
        }

        /// Construct a [`CoverageSlackCap`] from explicit per-axis headroom margins.
        #[inline]
        #[must_use]
        pub const fn from_limits(
            max_regions_slack: u64,
            max_functions_slack: u64,
            max_lines_slack: u64,
            max_branches_slack: u64,
        ) -> (out: Self)
            ensures
                out.spec_max_regions_slack() == max_regions_slack,
                out.spec_max_functions_slack() == max_functions_slack,
                out.spec_max_lines_slack() == max_lines_slack,
                out.spec_max_branches_slack() == max_branches_slack,
        {
            Self::new(
                max_regions_slack,
                max_functions_slack,
                max_lines_slack,
                max_branches_slack,
            )
        }

        /// Return the maximum allowed slack for `kind`.
        #[inline]
        #[must_use]
        pub const fn axis_cap(self, kind: CoverageAxis) -> (out: u64)
            ensures
                out == self.spec_axis_cap(kind),
        {
            match kind {
                CoverageAxis::Regions => self.max_regions_slack,
                CoverageAxis::Functions => self.max_functions_slack,
                CoverageAxis::Lines => self.max_lines_slack,
                CoverageAxis::Branches => self.max_branches_slack,
            }
        }

        /// Return `true` when `axis` passes `floor` on `kind` but leaves more
        /// slack (`limit - missed`) than allowed by this slack cap.
        #[inline]
        #[must_use]
        pub const fn exceeds_slack(
            self,
            floor: CoverageFloor,
            kind: CoverageAxis,
            axis: AxisCounts,
        ) -> (out: bool)
            ensures
                out == self.spec_exceeds_slack(floor, kind, axis),
        {
            let limit = floor.axis_limit(kind);
            let missed = axis.missed_count();
            missed <= limit && (limit - missed) > self.axis_cap(kind)
        }

        /// Return `true` when `totals` passes `floor` and every axis stays
        /// within the bounded slack cap below `floor`.
        #[inline]
        #[must_use]
        pub const fn within_slack(
            self,
            floor: CoverageFloor,
            totals: CoverageTotals,
        ) -> (out: bool)
            ensures
                out == self.spec_within_slack(floor, totals),
                out ==> floor.spec_passes_floor(totals),
        {
            floor.passes_floor(totals)
                && !self.exceeds_slack(floor, CoverageAxis::Regions, totals.axis(CoverageAxis::Regions))
                && !self.exceeds_slack(floor, CoverageAxis::Functions, totals.axis(CoverageAxis::Functions))
                && !self.exceeds_slack(floor, CoverageAxis::Lines, totals.axis(CoverageAxis::Lines))
                && !self.exceeds_slack(floor, CoverageAxis::Branches, totals.axis(CoverageAxis::Branches))
        }
    }

    impl CrateTier {
        /// Return the underlying raw `u8` tier in `0..=5`.
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                out <= 5,
        {
            *self.as_inner()
        }

        /// Specification predicate: `true` when `dep` lies strictly below `self` (`dep < self`).
        pub open spec fn spec_is_strictly_downward(self, dep: Self) -> bool {
            dep@ < self@
        }

        /// Return `true` when `dep` lies strictly below `self` (`dep.tier < pkg.tier`).
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn is_strictly_downward(self, dep: Self) -> (out: bool)
            ensures
                out == self.spec_is_strictly_downward(dep),
                out ==> self@ > 0,
        {
            *dep.as_inner() < *self.as_inner()
        }

        /// Classify a directed dependency from `self` (dependent) to `dep` (dependency).
        ///
        /// Verus proves that all `(pkg, dep)` tier pairs partition cleanly into
        /// `Tier0Forbidden`, `Upward`, `Lateral`, and `Downward`, with `Downward`
        /// matching strict downward tier order `dep@ < self@`.
        #[inline]
        #[must_use]
        pub const fn classify_dependency(self, dep: Self) -> (out: TierDependencyKind)
            ensures
                (self@ == 0) <==> matches!(out, TierDependencyKind::Tier0Forbidden),
                (self@ > 0 && dep@ > self@) <==> matches!(out, TierDependencyKind::Upward),
                (self@ > 0 && dep@ == self@) <==> matches!(out, TierDependencyKind::Lateral),
                (self@ > 0 && dep@ < self@) <==> matches!(out, TierDependencyKind::Downward),
                matches!(out, TierDependencyKind::Downward) <==> self.spec_is_strictly_downward(dep),
        {
            let from = *self.as_inner();
            let to = *dep.as_inner();
            if from == 0 {
                TierDependencyKind::Tier0Forbidden
            } else if to > from {
                TierDependencyKind::Upward
            } else if to == from {
                TierDependencyKind::Lateral
            } else {
                TierDependencyKind::Downward
            }
        }

        /// Prove that strict downward tier ordering is irreflexive, asymmetric, and
        /// transitive (hence acyclic across all workspace packages).
        pub proof fn lemma_strict_downward_is_strict_order(a: Self, b: Self, c: Self)
            ensures
                !a.spec_is_strictly_downward(a),
                a.spec_is_strictly_downward(b) ==> !b.spec_is_strictly_downward(a),
                (a.spec_is_strictly_downward(b) && b.spec_is_strictly_downward(c))
                    ==> a.spec_is_strictly_downward(c),
        {
        }
    }

    impl PublicTraitKind {
        /// Specification predicate: `true` when this trait requires a simulator `impl`.
        pub open spec fn spec_requires_sim_impl(self) -> bool {
            matches!(self, PublicTraitKind::Port)
        }

        /// Return `true` when this trait kind requires a simulator implementation.
        #[inline]
        #[must_use]
        pub const fn requires_sim_impl(self) -> (out: bool)
            ensures
                out == self.spec_requires_sim_impl(),
        {
            matches!(self, Self::Port)
        }
    }

    impl GitOid {
        /// Specification predicate: `true` when this OID is a 40-character placeholder
        /// whose final 16 hexadecimal bytes are all `'0'`.
        pub open spec fn spec_is_zero_padded_placeholder(self) -> bool {
            self@.len() == 40
                && forall|i: int| 24 <= i < 40 ==> #[trigger] self@[i] == b'0'
        }

        /// Return `true` when this OID is a 40-character zero-padded placeholder ending in
        /// sixteen `'0'` bytes (`"0000000000000000"`).
        ///
        /// Verus proves panic-free byte indexing and exact equivalence with
        /// [`Self::spec_is_zero_padded_placeholder`] using explicit trigger annotations.
        #[must_use]
        pub fn is_zero_padded_placeholder(&self) -> (out: bool)
            ensures
                out == self.spec_is_zero_padded_placeholder(),
        {
            let bytes = self.as_str().as_bytes();
            if bytes.len() != 40 {
                return false;
            }
            let mut i: usize = 24;
            while i < 40
                invariant
                    bytes@ == self@,
                    bytes.len() == 40,
                    24 <= i <= 40,
                    forall|j: int| 24 <= j < i as int ==> #[trigger] self@[j] == b'0',
                decreases 40 - i,
            {
                if bytes[i] != b'0' {
                    return false;
                }
                i += 1;
            }
            true
        }
    }

    impl NonEmptyProvenanceField {
        /// Specification helper: `true` for punctuation/space bytes trimmed around placeholder tokens.
        pub open spec fn spec_is_trim_byte(b: u8) -> bool {
            b == b'`' || b == b'.' || b == b' '
        }

        /// Specification helper: ASCII lowercase fold for a single byte.
        pub open spec fn spec_ascii_lower(b: u8) -> u8 {
            if b'A' <= b && b <= b'Z' {
                (b + 32) as u8
            } else {
                b
            }
        }

        /// Specification helper: first index at or after `lo` that is not a trim byte.
        pub open spec fn spec_trim_start(bytes: Seq<u8>, lo: int) -> int
            decreases bytes.len() - lo,
        {
            if 0 <= lo && lo < bytes.len() && Self::spec_is_trim_byte(bytes[lo]) {
                Self::spec_trim_start(bytes, lo + 1)
            } else {
                lo
            }
        }

        /// Specification helper: exclusive end index at or before `hi` after trimming trailing trim bytes.
        pub open spec fn spec_trim_end(bytes: Seq<u8>, start: int, hi: int) -> int
            decreases hi - start,
        {
            if start < hi && hi <= bytes.len() && Self::spec_is_trim_byte(bytes[hi - 1]) {
                Self::spec_trim_end(bytes, start, hi - 1)
            } else {
                hi
            }
        }

        /// Specification helper: `true` when `bytes[start..end]` case-insensitively matches
        /// one of the forbidden placeholder words (`tbd`, `todo`, `none`, `n/a`).
        pub open spec fn spec_is_placeholder_slice(bytes: Seq<u8>, start: int, end: int) -> bool {
            let len = end - start;
            if len == 3 && 0 <= start && end <= bytes.len() {
                let b0 = Self::spec_ascii_lower(bytes[start]);
                let b1 = Self::spec_ascii_lower(bytes[start + 1]);
                let b2 = Self::spec_ascii_lower(bytes[start + 2]);
                (b0 == b't' && b1 == b'b' && b2 == b'd')
                    || (b0 == b'n' && b1 == b'/' && b2 == b'a')
            } else if len == 4 && 0 <= start && end <= bytes.len() {
                let b0 = Self::spec_ascii_lower(bytes[start]);
                let b1 = Self::spec_ascii_lower(bytes[start + 1]);
                let b2 = Self::spec_ascii_lower(bytes[start + 2]);
                let b3 = Self::spec_ascii_lower(bytes[start + 3]);
                (b0 == b't' && b1 == b'o' && b2 == b'd' && b3 == b'o')
                    || (b0 == b'n' && b1 == b'o' && b2 == b'n' && b3 == b'e')
            } else {
                false
            }
        }

        /// Specification predicate: `true` when this provenance field is a forbidden placeholder
        /// (`tbd`, `todo`, `none`, `n/a`) after trimming `` ` ``, `.`, and ASCII spaces.
        pub open spec fn spec_is_placeholder(self) -> bool {
            let start = Self::spec_trim_start(self@, 0);
            let end = Self::spec_trim_end(self@, start, self@.len() as int);
            Self::spec_is_placeholder_slice(self@, start, end)
        }

        #[inline]
        const fn is_trim_byte(b: u8) -> (out: bool)
            ensures
                out == Self::spec_is_trim_byte(b),
        {
            b == b'`' || b == b'.' || b == b' '
        }

        #[inline]
        const fn ascii_lower(b: u8) -> (out: u8)
            ensures
                out == Self::spec_ascii_lower(b),
        {
            if b'A' <= b && b <= b'Z' {
                b + 32
            } else {
                b
            }
        }

        /// Return `true` when this field is a forbidden placeholder (`tbd`, `todo`, `none`, `n/a`).
        #[must_use]
        pub fn is_placeholder(&self) -> (out: bool)
            ensures
                out == self.spec_is_placeholder(),
        {
            let bytes = self.as_str().as_bytes();
            let total = bytes.len();
            let mut start: usize = 0;
            while start < total && Self::is_trim_byte(bytes[start])
                invariant
                    bytes@ == self@,
                    total == bytes.len(),
                    start <= total,
                    Self::spec_trim_start(bytes@, start as int) == Self::spec_trim_start(bytes@, 0),
                decreases total - start,
            {
                start += 1;
            }
            let mut end: usize = total;
            while end > start && Self::is_trim_byte(bytes[end - 1])
                invariant
                    bytes@ == self@,
                    total == bytes.len(),
                    start <= end <= total,
                    start as int == Self::spec_trim_start(bytes@, 0),
                    Self::spec_trim_end(bytes@, start as int, end as int)
                        == Self::spec_trim_end(bytes@, start as int, total as int),
                decreases end - start,
            {
                end -= 1;
            }
            let len = end - start;
            if len == 3 {
                let b0 = Self::ascii_lower(bytes[start]);
                let b1 = Self::ascii_lower(bytes[start + 1]);
                let b2 = Self::ascii_lower(bytes[start + 2]);
                (b0 == b't' && b1 == b'b' && b2 == b'd')
                    || (b0 == b'n' && b1 == b'/' && b2 == b'a')
            } else if len == 4 {
                let b0 = Self::ascii_lower(bytes[start]);
                let b1 = Self::ascii_lower(bytes[start + 1]);
                let b2 = Self::ascii_lower(bytes[start + 2]);
                let b3 = Self::ascii_lower(bytes[start + 3]);
                (b0 == b't' && b1 == b'o' && b2 == b'd' && b3 == b'o')
                    || (b0 == b'n' && b1 == b'o' && b2 == b'n' && b3 == b'e')
            } else {
                false
            }
        }
    }

    impl SourceLineNumber {
        /// Return the underlying one-based source line number (`1..=10_000_000`).
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 10_000_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying one-based source line number as `usize` (`1..=10_000_000`).
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@ as usize,
                1 <= out && out <= 10_000_000,
        {
            self.as_inner().get() as usize
        }
    }

    impl SourceColumnNumber {
        /// Return the underlying one-based source column number (`1..=1_000_000`).
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 1_000_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying one-based source column number as `usize` (`1..=1_000_000`).
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@ as usize,
                1 <= out && out <= 1_000_000,
        {
            self.as_inner().get() as usize
        }
    }

    /// Minimum permitted per-mutant timeout in seconds (`5`).
    pub const MIN_MUTANT_TIMEOUT_SECS: u16 = 5;

    /// Default per-mutant timeout in seconds (`120`).
    pub const DEFAULT_MUTANT_TIMEOUT_SECS: u16 = 120;

    /// Maximum permitted per-mutant timeout in seconds (`600`).
    pub const MAX_MUTANT_TIMEOUT_SECS: u16 = 600;

    /// Prove that [`DEFAULT_MUTANT_TIMEOUT_SECS`] lies within [`MutantTimeoutSecs`] bounds.
    pub proof fn lemma_default_mutant_timeout_in_bounds()
        ensures
            MIN_MUTANT_TIMEOUT_SECS <= DEFAULT_MUTANT_TIMEOUT_SECS,
            DEFAULT_MUTANT_TIMEOUT_SECS <= MAX_MUTANT_TIMEOUT_SECS,
    {
    }

    impl MutantTimeoutSecs {
        /// Construct the default per-mutant timeout (`120` seconds).
        #[inline]
        #[must_use]
        pub const fn default_timeout() -> (out: Self)
            ensures
                out@ == DEFAULT_MUTANT_TIMEOUT_SECS,
                MIN_MUTANT_TIMEOUT_SECS <= out@ && out@ <= MAX_MUTANT_TIMEOUT_SECS,
        {
            Self::const_new::<DEFAULT_MUTANT_TIMEOUT_SECS>()
        }

        /// Return the underlying per-mutant timeout in seconds (`5..=600`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                MIN_MUTANT_TIMEOUT_SECS <= out && out <= MAX_MUTANT_TIMEOUT_SECS,
        {
            self.as_inner().get()
        }

        /// Construct a [`MutantTimeoutSecs`] from a raw `u16` in `5..=600`.
        #[inline]
        #[must_use]
        pub fn from_u16(raw: u16) -> (out: Option<Self>)
            ensures
                (MIN_MUTANT_TIMEOUT_SECS <= raw && raw <= MAX_MUTANT_TIMEOUT_SECS) <==> out is Some,
                out matches Some(val) ==> val@ == raw,
        {
            let nz = NonZeroU16::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl DstMutantsMode {
        /// Specification predicate: `true` when `self` only lists mutants without running tests.
        pub open spec fn spec_is_list_only(self) -> bool {
            matches!(self, DstMutantsMode::List)
        }

        /// Return `true` when this mode only lists mutants without compiling or running tests.
        #[inline]
        #[must_use]
        pub const fn is_list_only(self) -> (out: bool)
            ensures
                out == self.spec_is_list_only(),
        {
            matches!(self, Self::List)
        }
    }

    /// Minimum permitted DST sweep seed count (`1`).
    pub const MIN_DST_SEED_COUNT: u32 = 1;

    /// Default seed count for `DstSweepProfile::Bounded` (`64`).
    pub const BOUNDED_DST_SEED_COUNT: u32 = 64;

    /// Default seed count for `DstSweepProfile::Deep` (`256`).
    pub const DEFAULT_DST_SEED_COUNT: u32 = 256;

    /// Default seed count for `DstSweepProfile::Full` (`1024`).
    pub const FULL_DST_SEED_COUNT: u32 = 1024;

    /// Maximum permitted DST sweep seed count (`100_000`).
    pub const MAX_DST_SEED_COUNT: u32 = 100_000;

    /// Minimum permitted DST confluence trials (`1`).
    pub const MIN_DST_CONFLUENCE_TRIALS: u8 = 1;

    /// Default DST confluence trials (`8`).
    pub const DEFAULT_DST_CONFLUENCE_TRIALS: u8 = 8;

    /// Maximum permitted DST confluence trials (`64`).
    pub const MAX_DST_CONFLUENCE_TRIALS: u8 = 64;

    /// Prove that all default DST sweep seed counts lie within [`DstSeedCount`] bounds.
    pub proof fn lemma_default_dst_seed_counts_in_bounds()
        ensures
            MIN_DST_SEED_COUNT <= BOUNDED_DST_SEED_COUNT,
            BOUNDED_DST_SEED_COUNT <= DEFAULT_DST_SEED_COUNT,
            DEFAULT_DST_SEED_COUNT <= FULL_DST_SEED_COUNT,
            FULL_DST_SEED_COUNT <= MAX_DST_SEED_COUNT,
    {
    }

    /// Prove that [`DEFAULT_DST_CONFLUENCE_TRIALS`] lies within [`DstConfluenceTrials`] bounds.
    pub proof fn lemma_default_dst_confluence_trials_in_bounds()
        ensures
            MIN_DST_CONFLUENCE_TRIALS <= DEFAULT_DST_CONFLUENCE_TRIALS,
            DEFAULT_DST_CONFLUENCE_TRIALS <= MAX_DST_CONFLUENCE_TRIALS,
    {
    }

    impl DstSeedCount {
        /// Return the underlying seed count in `1..=100_000`.
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                MIN_DST_SEED_COUNT <= out && out <= MAX_DST_SEED_COUNT,
        {
            self.as_inner().get()
        }

        /// Construct a [`DstSeedCount`] from a raw `u32` in `1..=100_000`.
        #[inline]
        #[must_use]
        pub fn from_u32(raw: u32) -> (out: Option<Self>)
            ensures
                (MIN_DST_SEED_COUNT <= raw && raw <= MAX_DST_SEED_COUNT) <==> out is Some,
                out matches Some(val) ==> val@ == raw,
        {
            let nz = NonZeroU32::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl DstConfluenceTrials {
        /// Construct the default replay-confluence trial count (`8`).
        #[inline]
        #[must_use]
        pub const fn default_trials() -> (out: Self)
            ensures
                out@ == DEFAULT_DST_CONFLUENCE_TRIALS,
                MIN_DST_CONFLUENCE_TRIALS <= out@ && out@ <= MAX_DST_CONFLUENCE_TRIALS,
        {
            Self::const_new::<DEFAULT_DST_CONFLUENCE_TRIALS>()
        }

        /// Return the underlying trial count in `1..=64`.
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                MIN_DST_CONFLUENCE_TRIALS <= out && out <= MAX_DST_CONFLUENCE_TRIALS,
        {
            self.as_inner().get()
        }

        /// Construct a [`DstConfluenceTrials`] from a raw `u8` in `1..=64`.
        #[inline]
        #[must_use]
        pub fn from_u8(raw: u8) -> (out: Option<Self>)
            ensures
                (MIN_DST_CONFLUENCE_TRIALS <= raw && raw <= MAX_DST_CONFLUENCE_TRIALS) <==> out is Some,
                out matches Some(val) ==> val@ == raw,
        {
            let nz = NonZeroU8::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl DstSweepProfile {
        /// Specification predicate: `true` when `self` includes `#[ignore]` deep-sweep tests.
        pub open spec fn spec_runs_ignored(self) -> bool {
            !matches!(self, DstSweepProfile::Bounded)
        }

        /// Return `true` when this profile runs `#[ignore]` stress tests (`Deep` or `Full`).
        #[inline]
        #[must_use]
        pub const fn runs_ignored(self) -> (out: bool)
            ensures
                out == self.spec_runs_ignored(),
        {
            !matches!(self, Self::Bounded)
        }

        /// Return the calibrated default [`DstSeedCount`] for this profile.
        #[inline]
        #[must_use]
        pub const fn default_seed_count(self) -> (out: DstSeedCount)
            ensures
                match self {
                    DstSweepProfile::Bounded => out@ == BOUNDED_DST_SEED_COUNT,
                    DstSweepProfile::Deep => out@ == DEFAULT_DST_SEED_COUNT,
                    DstSweepProfile::Full => out@ == FULL_DST_SEED_COUNT,
                },
        {
            match self {
                Self::Bounded => DstSeedCount::const_new::<BOUNDED_DST_SEED_COUNT>(),
                Self::Deep => DstSeedCount::const_new::<DEFAULT_DST_SEED_COUNT>(),
                Self::Full => DstSeedCount::const_new::<FULL_DST_SEED_COUNT>(),
            }
        }
    }

    impl DstTrackSelectionMode {
        /// Specification predicate: `true` when every `SEED_WINDOW_TRACKS` track must produce a receipt.
        pub open spec fn spec_requires_all_seed_tracks(self) -> bool {
            !matches!(self, DstTrackSelectionMode::Filtered)
        }

        /// Return `true` when every `SEED_WINDOW_TRACKS` track must produce a receipt
        /// (`AllTests` and `SeedTracksOnly`, never `Filtered`).
        #[inline]
        #[must_use]
        pub const fn requires_all_seed_tracks(self) -> (out: bool)
            ensures
                out == self.spec_requires_all_seed_tracks(),
        {
            !matches!(self, Self::Filtered)
        }

        /// Return `true` when only the `SEED_WINDOW_TRACKS` tests in `sim_scenarios` execute.
        #[inline]
        #[must_use]
        pub const fn is_seed_tracks_only(self) -> (out: bool)
            ensures
                out <==> matches!(self, Self::SeedTracksOnly),
        {
            matches!(self, Self::SeedTracksOnly)
        }
    }

    impl PullRequestNumber {
        /// Return the underlying pull request number (`>= 1`).
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out >= 1,
        {
            self.as_inner().get()
        }

        /// Construct a [`PullRequestNumber`] from a raw non-zero `u32`.
        #[inline]
        #[must_use]
        pub fn from_u32(raw: u32) -> (out: Option<Self>)
            ensures
                (raw >= 1) <==> out is Some,
                out matches Some(val) ==> val@ == raw,
        {
            let nz = NonZeroU32::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl QueuePlace {
        /// Return the place in the merge line (`>= 1`).
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out >= 1,
        {
            self.as_inner().get()
        }

        /// Construct a [`QueuePlace`] from a raw non-zero `u32`.
        #[inline]
        #[must_use]
        pub fn from_u32(raw: u32) -> (out: Option<Self>)
            ensures
                (raw >= 1) <==> out is Some,
                out matches Some(val) ==> val@ == raw,
        {
            let nz = NonZeroU32::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl PrMergeStateStatus {
        /// Specification predicate: `true` when GitHub reports a clean fast-forwardable merge state.
        pub open spec fn spec_is_ready_for_ff(self) -> bool {
            matches!(self, PrMergeStateStatus::Clean | PrMergeStateStatus::HasHooks)
        }

        /// Return `true` when GitHub reports `CLEAN` or `HAS_HOOKS`.
        #[inline]
        #[must_use]
        pub const fn is_ready_for_ff(self) -> (out: bool)
            ensures
                out == self.spec_is_ready_for_ff(),
        {
            matches!(self, Self::Clean | Self::HasHooks)
        }
    }

    impl PrReviewDecision {
        /// Specification predicate: `true` when this review decision blocks merging.
        pub open spec fn spec_blocks_merge(self) -> bool {
            !matches!(self, PrReviewDecision::Approved)
        }

        /// Return `true` when this review decision (`CHANGES_REQUESTED` or `REVIEW_REQUIRED`) blocks merging.
        #[inline]
        #[must_use]
        pub const fn blocks_merge(self) -> (out: bool)
            ensures
                out == self.spec_blocks_merge(),
        {
            !matches!(self, Self::Approved)
        }
    }

    /// Minimum permitted canary seeds per window (`1`).
    pub const MIN_CANARY_WINDOW_SIZE: u8 = 1;

    /// Default canary seeds per window (`2`: window 1 is `[0..2)`, window 2 is `[2..4)`, target seed `3`).
    pub const DEFAULT_CANARY_WINDOW_SIZE: u8 = 2;

    /// Maximum permitted canary seeds per window (`16`).
    pub const MAX_CANARY_WINDOW_SIZE: u8 = 16;

    /// Minimum permitted canary per-pass watch budget in seconds (`30`).
    pub const MIN_CANARY_PASS_BUDGET_SECS: u16 = 30;

    /// Default canary per-pass watch budget in seconds (`600`).
    pub const DEFAULT_CANARY_PASS_BUDGET_SECS: u16 = 600;

    /// Maximum permitted canary per-pass watch budget in seconds (`3_600`).
    pub const MAX_CANARY_PASS_BUDGET_SECS: u16 = 3_600;

    /// Prove that canary window and pass-budget defaults lie strictly within their domains.
    pub proof fn lemma_canary_defaults_in_bounds()
        ensures
            MIN_CANARY_WINDOW_SIZE <= DEFAULT_CANARY_WINDOW_SIZE,
            DEFAULT_CANARY_WINDOW_SIZE <= MAX_CANARY_WINDOW_SIZE,
            MIN_CANARY_PASS_BUDGET_SECS <= DEFAULT_CANARY_PASS_BUDGET_SECS,
            DEFAULT_CANARY_PASS_BUDGET_SECS <= MAX_CANARY_PASS_BUDGET_SECS,
    {
    }

    impl DstCanarySelection {
        /// Specification predicate: `true` when `self` includes `target`.
        pub open spec fn spec_includes(self, target: DstCanaryTarget) -> bool {
            match self {
                DstCanarySelection::All => true,
                DstCanarySelection::Kernel => matches!(target, DstCanaryTarget::Kernel),
                DstCanarySelection::FileStore => matches!(target, DstCanaryTarget::FileStore),
                DstCanarySelection::App => matches!(target, DstCanaryTarget::App),
            }
        }

        /// Return `true` when `self` includes `target`.
        #[inline]
        #[must_use]
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "Verus-verified domain helper exercised by xtask unit/property tests and Verus proofs"
            )
        )]
        pub const fn includes(self, target: DstCanaryTarget) -> (out: bool)
            ensures
                out == self.spec_includes(target),
        {
            match self {
                Self::All => true,
                Self::Kernel => matches!(target, DstCanaryTarget::Kernel),
                Self::FileStore => matches!(target, DstCanaryTarget::FileStore),
                Self::App => matches!(target, DstCanaryTarget::App),
            }
        }
    }

    impl CanaryWindowSize {
        /// Construct the default canary window size (`2` seeds per window).
        #[inline]
        #[must_use]
        pub const fn default_window() -> (out: Self)
            ensures
                out@ == DEFAULT_CANARY_WINDOW_SIZE,
                MIN_CANARY_WINDOW_SIZE <= out@ && out@ <= MAX_CANARY_WINDOW_SIZE,
        {
            Self::const_new::<DEFAULT_CANARY_WINDOW_SIZE>()
        }

        /// Return the underlying seeds-per-window count (`1..=16`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                MIN_CANARY_WINDOW_SIZE <= out && out <= MAX_CANARY_WINDOW_SIZE,
        {
            self.as_inner().get()
        }

        /// Construct a [`CanaryWindowSize`] from a raw `u8` in `1..=16`.
        #[inline]
        #[must_use]
        pub fn from_u8(raw: u8) -> (out: Option<Self>)
            ensures
                (MIN_CANARY_WINDOW_SIZE <= raw && raw <= MAX_CANARY_WINDOW_SIZE) <==> out is Some,
                out matches Some(val) ==> val@ == raw,
        {
            let nz = NonZeroU8::new(raw)?;
            Self::try_new(nz).ok()
        }

        /// Return the inclusive start seed of Window 2 (`== window_size`), immediately after Window 1 `[0..window_size)`.
        #[inline]
        #[must_use]
        pub const fn second_window_start(self) -> (out: u64)
            ensures
                out == self@ as u64,
                out >= 1,
        {
            self.as_u8() as u64
        }

        /// Return the exclusive end seed of Window 2 (`== 2 * window_size`).
        #[inline]
        #[must_use]
        pub const fn second_window_next(self) -> (out: u64)
            ensures
                out == (self@ as u64) * 2,
                out > self@ as u64,
        {
            (self.as_u8() as u64) * 2
        }

        /// Return the planted failing seed (`2 * window_size - 1`), proven strictly
        /// outside Window 1 `[0..window_size)` and strictly inside Window 2 `[window_size..2*window_size)`.
        #[inline]
        #[must_use]
        pub const fn target_seed(self) -> (out: u64)
            ensures
                out == (self@ as u64) * 2 - 1,
                out >= self@ as u64,
                out < (self@ as u64) * 2,
        {
            self.second_window_next() - 1
        }
    }

    impl CanaryPassBudgetSecs {
        /// Construct the default per-pass watch budget (`600` seconds).
        #[inline]
        #[must_use]
        pub const fn default_budget() -> (out: Self)
            ensures
                out@ == DEFAULT_CANARY_PASS_BUDGET_SECS,
                MIN_CANARY_PASS_BUDGET_SECS <= out@ && out@ <= MAX_CANARY_PASS_BUDGET_SECS,
        {
            Self::const_new::<DEFAULT_CANARY_PASS_BUDGET_SECS>()
        }

        /// Return the underlying pass budget in seconds (`30..=3_600`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                MIN_CANARY_PASS_BUDGET_SECS <= out && out <= MAX_CANARY_PASS_BUDGET_SECS,
        {
            self.as_inner().get()
        }

        /// Construct a [`CanaryPassBudgetSecs`] from a raw `u16` in `30..=3_600`.
        #[inline]
        #[must_use]
        pub fn from_u16(raw: u16) -> (out: Option<Self>)
            ensures
                (MIN_CANARY_PASS_BUDGET_SECS <= raw && raw <= MAX_CANARY_PASS_BUDGET_SECS)
                    <==> out is Some,
                out matches Some(val) ==> val@ == raw,
        {
            let nz = NonZeroU16::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    /// Disjoint routing classification of a [`VerifyCheck`] into either a
    /// [`TopLevelVerifyCheck`] or a [`RatchetVerifyCheck`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum VerifyCheckKind {
        /// Top-level hygiene check executed directly by `main.rs::run_verify`.
        TopLevel(TopLevelVerifyCheck),
        /// Mechanical SDLC ratchet check executed by `verify_checks::run_all`.
        Ratchet(RatchetVerifyCheck),
    }

    impl VerifyCheck {
        /// Specification classification of `self` into its disjoint top-level or ratchet routing group.
        pub open spec fn spec_classify(self) -> VerifyCheckKind {
            match self {
                VerifyCheck::NoPython => VerifyCheckKind::TopLevel(TopLevelVerifyCheck::NoPython),
                VerifyCheck::TcbManifest => {
                    VerifyCheckKind::TopLevel(TopLevelVerifyCheck::TcbManifest)
                }
                VerifyCheck::RustHygiene => {
                    VerifyCheckKind::TopLevel(TopLevelVerifyCheck::RustHygiene)
                }
                VerifyCheck::Tier0Isolation => {
                    VerifyCheckKind::TopLevel(TopLevelVerifyCheck::Tier0Isolation)
                }
                VerifyCheck::GlossaryForbiddenSynonyms => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GlossaryForbiddenSynonyms)
                }
                VerifyCheck::NoPersonalPaths => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoPersonalPaths)
                }
                VerifyCheck::TestsBeforeProptests => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::TestsBeforeProptests)
                }
                VerifyCheck::ExternalTestLayout => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::ExternalTestLayout)
                }
                VerifyCheck::ProptestModuleIsolation => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::ProptestModuleIsolation)
                }
                VerifyCheck::BlackboxUnitPropImports => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::BlackboxUnitPropImports)
                }
                VerifyCheck::VerusFeatureForwarding => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerusFeatureForwarding)
                }
                VerifyCheck::VerinCratesEnableVerus => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinCratesEnableVerus)
                }
                VerifyCheck::NoLoadSnapshotUnwrapOrDefault => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoLoadSnapshotUnwrapOrDefault)
                }
                VerifyCheck::NoOracleFingerprintSort => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoOracleFingerprintSort)
                }
                VerifyCheck::SkillsArtifacts => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::SkillsArtifacts)
                }
                VerifyCheck::GherkinScenarioTagParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GherkinScenarioTagParity)
                }
                VerifyCheck::GherkinNoImplementationLeakage => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GherkinNoImplementationLeakage)
                }
                VerifyCheck::GenericJsonSchemaId => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GenericJsonSchemaId)
                }
                VerifyCheck::GithubWorkflowsPinned => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GithubWorkflowsPinned)
                }
                VerifyCheck::VerinPinParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinPinParity)
                }
                VerifyCheck::PortParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::PortParity)
                }
                VerifyCheck::ArchitectureDocParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::ArchitectureDocParity)
                }
                VerifyCheck::CrateTierDependencies => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::CrateTierDependencies)
                }
                VerifyCheck::CompositionRootIsolation => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::CompositionRootIsolation)
                }
                VerifyCheck::XtaskCommandDocParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::XtaskCommandDocParity)
                }
                VerifyCheck::PlanYamlProvenance => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::PlanYamlProvenance)
                }
                VerifyCheck::PlanYamlPortBudget => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::PlanYamlPortBudget)
                }
                VerifyCheck::ConstraintProvenance => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::ConstraintProvenance)
                }
                VerifyCheck::PreferencesUnionProvenance => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::PreferencesUnionProvenance)
                }
                VerifyCheck::DocRepoPathReferences => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::DocRepoPathReferences)
                }
                VerifyCheck::VerinDomainBacking => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinDomainBacking)
                }
                VerifyCheck::EnsuresSnapshot => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::EnsuresSnapshot)
                }
            }
        }

        /// Specification inverse mapping from [`VerifyCheckKind`] back to [`VerifyCheck`].
        pub open spec fn spec_from_kind(kind: VerifyCheckKind) -> VerifyCheck {
            match kind {
                VerifyCheckKind::TopLevel(TopLevelVerifyCheck::NoPython) => VerifyCheck::NoPython,
                VerifyCheckKind::TopLevel(TopLevelVerifyCheck::TcbManifest) => {
                    VerifyCheck::TcbManifest
                }
                VerifyCheckKind::TopLevel(TopLevelVerifyCheck::RustHygiene) => {
                    VerifyCheck::RustHygiene
                }
                VerifyCheckKind::TopLevel(TopLevelVerifyCheck::Tier0Isolation) => {
                    VerifyCheck::Tier0Isolation
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::GlossaryForbiddenSynonyms) => {
                    VerifyCheck::GlossaryForbiddenSynonyms
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoPersonalPaths) => {
                    VerifyCheck::NoPersonalPaths
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::TestsBeforeProptests) => {
                    VerifyCheck::TestsBeforeProptests
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::ExternalTestLayout) => {
                    VerifyCheck::ExternalTestLayout
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::ProptestModuleIsolation) => {
                    VerifyCheck::ProptestModuleIsolation
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::BlackboxUnitPropImports) => {
                    VerifyCheck::BlackboxUnitPropImports
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerusFeatureForwarding) => {
                    VerifyCheck::VerusFeatureForwarding
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinCratesEnableVerus) => {
                    VerifyCheck::VerinCratesEnableVerus
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoLoadSnapshotUnwrapOrDefault) => {
                    VerifyCheck::NoLoadSnapshotUnwrapOrDefault
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoOracleFingerprintSort) => {
                    VerifyCheck::NoOracleFingerprintSort
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::SkillsArtifacts) => {
                    VerifyCheck::SkillsArtifacts
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::GherkinScenarioTagParity) => {
                    VerifyCheck::GherkinScenarioTagParity
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::GherkinNoImplementationLeakage) => {
                    VerifyCheck::GherkinNoImplementationLeakage
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::GenericJsonSchemaId) => {
                    VerifyCheck::GenericJsonSchemaId
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::GithubWorkflowsPinned) => {
                    VerifyCheck::GithubWorkflowsPinned
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinPinParity) => {
                    VerifyCheck::VerinPinParity
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::PortParity) => {
                    VerifyCheck::PortParity
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::ArchitectureDocParity) => {
                    VerifyCheck::ArchitectureDocParity
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::CrateTierDependencies) => {
                    VerifyCheck::CrateTierDependencies
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::CompositionRootIsolation) => {
                    VerifyCheck::CompositionRootIsolation
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::XtaskCommandDocParity) => {
                    VerifyCheck::XtaskCommandDocParity
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::PlanYamlProvenance) => {
                    VerifyCheck::PlanYamlProvenance
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::PlanYamlPortBudget) => {
                    VerifyCheck::PlanYamlPortBudget
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::ConstraintProvenance) => {
                    VerifyCheck::ConstraintProvenance
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::PreferencesUnionProvenance) => {
                    VerifyCheck::PreferencesUnionProvenance
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::DocRepoPathReferences) => {
                    VerifyCheck::DocRepoPathReferences
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinDomainBacking) => {
                    VerifyCheck::VerinDomainBacking
                }
                VerifyCheckKind::Ratchet(RatchetVerifyCheck::EnsuresSnapshot) => {
                    VerifyCheck::EnsuresSnapshot
                }
            }
        }

        /// Classify `self` into either a [`TopLevelVerifyCheck`] or a [`RatchetVerifyCheck`].
        #[inline]
        #[must_use]
        pub const fn classify(self) -> (out: VerifyCheckKind)
            ensures
                out == self.spec_classify(),
        {
            match self {
                Self::NoPython => VerifyCheckKind::TopLevel(TopLevelVerifyCheck::NoPython),
                Self::TcbManifest => VerifyCheckKind::TopLevel(TopLevelVerifyCheck::TcbManifest),
                Self::RustHygiene => VerifyCheckKind::TopLevel(TopLevelVerifyCheck::RustHygiene),
                Self::Tier0Isolation => {
                    VerifyCheckKind::TopLevel(TopLevelVerifyCheck::Tier0Isolation)
                }
                Self::GlossaryForbiddenSynonyms => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GlossaryForbiddenSynonyms)
                }
                Self::NoPersonalPaths => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoPersonalPaths)
                }
                Self::TestsBeforeProptests => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::TestsBeforeProptests)
                }
                Self::ExternalTestLayout => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::ExternalTestLayout)
                }
                Self::ProptestModuleIsolation => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::ProptestModuleIsolation)
                }
                Self::BlackboxUnitPropImports => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::BlackboxUnitPropImports)
                }
                Self::VerusFeatureForwarding => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerusFeatureForwarding)
                }
                Self::VerinCratesEnableVerus => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinCratesEnableVerus)
                }
                Self::NoLoadSnapshotUnwrapOrDefault => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoLoadSnapshotUnwrapOrDefault)
                }
                Self::NoOracleFingerprintSort => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::NoOracleFingerprintSort)
                }
                Self::SkillsArtifacts => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::SkillsArtifacts)
                }
                Self::GherkinScenarioTagParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GherkinScenarioTagParity)
                }
                Self::GherkinNoImplementationLeakage => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GherkinNoImplementationLeakage)
                }
                Self::GenericJsonSchemaId => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GenericJsonSchemaId)
                }
                Self::GithubWorkflowsPinned => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::GithubWorkflowsPinned)
                }
                Self::VerinPinParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinPinParity)
                }
                Self::PortParity => VerifyCheckKind::Ratchet(RatchetVerifyCheck::PortParity),
                Self::ArchitectureDocParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::ArchitectureDocParity)
                }
                Self::CrateTierDependencies => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::CrateTierDependencies)
                }
                Self::CompositionRootIsolation => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::CompositionRootIsolation)
                }
                Self::XtaskCommandDocParity => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::XtaskCommandDocParity)
                }
                Self::PlanYamlProvenance => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::PlanYamlProvenance)
                }
                Self::PlanYamlPortBudget => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::PlanYamlPortBudget)
                }
                Self::ConstraintProvenance => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::ConstraintProvenance)
                }
                Self::PreferencesUnionProvenance => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::PreferencesUnionProvenance)
                }
                Self::DocRepoPathReferences => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::DocRepoPathReferences)
                }
                Self::VerinDomainBacking => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::VerinDomainBacking)
                }
                Self::EnsuresSnapshot => {
                    VerifyCheckKind::Ratchet(RatchetVerifyCheck::EnsuresSnapshot)
                }
            }
        }
    }

    /// Prove that `VerifyCheck::spec_classify` is left-inverted by `spec_from_kind` (injective).
    pub proof fn lemma_verify_check_classify_bijection(check: VerifyCheck)
        ensures
            VerifyCheck::spec_from_kind(check.spec_classify()) == check,
    {
    }

    /// Prove that `VerifyCheck::spec_classify` is right-inverted by `spec_from_kind` (surjective).
    pub proof fn lemma_verify_check_kind_round_trip(kind: VerifyCheckKind)
        ensures
            VerifyCheck::spec_from_kind(kind).spec_classify() == kind,
    {
    }

    /// Observed state of one remote ref re-checked right before `git push` in `pr merge`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PrePushRefStatus {
        /// Remote ref is present and matches the expected verified commit SHA.
        Matched,
        /// Remote ref is present and points to a different commit SHA.
        Changed,
        /// Remote ref is absent from `git ls-remote` output.
        Missing,
    }

    /// Pre-push authorization outcome derived from the remote base branch and PR head states.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PrePushDecision {
        /// Both the remote base ref and the remote PR head ref still match their verified SHAs.
        AllowPush,
        /// The remote base ref was missing from `git ls-remote` output.
        BaseMissing,
        /// The remote base ref moved to a different commit SHA.
        BaseChanged,
        /// The remote PR head ref was missing from `git ls-remote` output.
        PrHeadMissing,
        /// The remote PR head ref moved to a different commit SHA.
        PrHeadChanged,
    }

    /// Specification decision for whether `pr merge` may push the verified PR head.
    pub open spec fn spec_decide_pre_push(
        base: PrePushRefStatus,
        pr_head: PrePushRefStatus,
    ) -> PrePushDecision {
        match base {
            PrePushRefStatus::Missing => PrePushDecision::BaseMissing,
            PrePushRefStatus::Changed => PrePushDecision::BaseChanged,
            PrePushRefStatus::Matched => match pr_head {
                PrePushRefStatus::Missing => PrePushDecision::PrHeadMissing,
                PrePushRefStatus::Changed => PrePushDecision::PrHeadChanged,
                PrePushRefStatus::Matched => PrePushDecision::AllowPush,
            },
        }
    }

    /// Authorize a `pr merge` push only when both the remote base branch and the
    /// remote PR head still match their verified SHAs.
    #[inline]
    #[must_use]
    pub const fn decide_pre_push(
        base: PrePushRefStatus,
        pr_head: PrePushRefStatus,
    ) -> (out: PrePushDecision)
        ensures
            out == spec_decide_pre_push(base, pr_head),
            (out == PrePushDecision::AllowPush)
                <==> (base == PrePushRefStatus::Matched
                    && pr_head == PrePushRefStatus::Matched),
            (base == PrePushRefStatus::Missing) ==> (out == PrePushDecision::BaseMissing),
            (base == PrePushRefStatus::Changed) ==> (out == PrePushDecision::BaseChanged),
            (base == PrePushRefStatus::Matched && pr_head == PrePushRefStatus::Missing)
                ==> (out == PrePushDecision::PrHeadMissing),
            (base == PrePushRefStatus::Matched && pr_head == PrePushRefStatus::Changed)
                ==> (out == PrePushDecision::PrHeadChanged),
    {
        match base {
            PrePushRefStatus::Missing => PrePushDecision::BaseMissing,
            PrePushRefStatus::Changed => PrePushDecision::BaseChanged,
            PrePushRefStatus::Matched => match pr_head {
                PrePushRefStatus::Missing => PrePushDecision::PrHeadMissing,
                PrePushRefStatus::Changed => PrePushDecision::PrHeadChanged,
                PrePushRefStatus::Matched => PrePushDecision::AllowPush,
            },
        }
    }

    /// Prove that `spec_decide_pre_push` permits pushing if and only if both
    /// inputs are `PrePushRefStatus::Matched`.
    ///
    /// Note: this lemma proves only the pure decision table in
    /// `spec_decide_pre_push`; it does not prove that remote refs were read,
    /// parsed, or compared accurately against the pushed repository.
    pub proof fn lemma_allow_push_requires_both_refs_matched(
        base: PrePushRefStatus,
        pr_head: PrePushRefStatus,
    )
        ensures
            (spec_decide_pre_push(base, pr_head) == PrePushDecision::AllowPush)
                <==> (base == PrePushRefStatus::Matched
                    && pr_head == PrePushRefStatus::Matched),
    {
    }

    /// Prove that a missing or replaced PR head input never yields `AllowPush`
    /// in `spec_decide_pre_push`, even when the base input is `Matched`.
    ///
    /// Note: this lemma proves only the pure decision table in
    /// `spec_decide_pre_push`; it does not prove that remote refs were read,
    /// parsed, or compared accurately against the pushed repository.
    pub proof fn lemma_unmatched_pr_head_never_allows_push(
        base: PrePushRefStatus,
        pr_head: PrePushRefStatus,
    )
        requires
            pr_head != PrePushRefStatus::Matched,
        ensures
            spec_decide_pre_push(base, pr_head) != PrePushDecision::AllowPush,
    {
    }
}

/// Supported `cargo xtask pr <subcommand>` actions.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrSubcommand {
    /// Validate inputs, render `.github/pull_request_template.md`, and open a pull request.
    #[verin(wire = "create")]
    Create,
    /// Validate inputs, optionally re-render `.github/pull_request_template.md`, and update an open pull request.
    #[verin(wire = "edit")]
    Edit,
    /// Strictly verify review threads, CI, ancestry, and topology before fast-forward merging a pull request.
    #[verin(wire = "merge")]
    Merge,
}

/// Closed set of conventional pull request title types (`type(scope): summary`).
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConventionalCommitType {
    /// New user-facing or operator-facing capability.
    #[verin(wire = "feat")]
    Feat,
    /// Defect fix.
    #[verin(wire = "fix")]
    Fix,
    /// Behavior-preserving structural refactor.
    #[verin(wire = "refactor")]
    Refactor,
    /// Documentation or specification update.
    #[verin(wire = "docs")]
    Docs,
    /// Maintenance, planning, or repository chore.
    #[verin(wire = "chore")]
    Chore,
    /// Test coverage or test harness change.
    #[verin(wire = "test")]
    Test,
    /// Continuous integration workflow or gate change.
    #[verin(wire = "ci")]
    Ci,
    /// Performance improvement.
    #[verin(wire = "perf")]
    Perf,
    /// Build system or dependency change.
    #[verin(wire = "build")]
    Build,
    /// Formatting or style-only change.
    #[verin(wire = "style")]
    Style,
    /// Revert of a previous change.
    #[verin(wire = "revert")]
    Revert,
}

/// Lowercase branch-name verb corresponding 1:1 with [`AtomicCommitVerb`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BranchVerb {
    /// Lowercase branch verb for [`AtomicCommitVerb::Remove`].
    #[verin(wire = "remove")]
    Remove,
    /// Lowercase branch verb for [`AtomicCommitVerb::Fix`].
    #[verin(wire = "fix")]
    Fix,
    /// Lowercase branch verb for [`AtomicCommitVerb::Move`].
    #[verin(wire = "move")]
    Move,
    /// Lowercase branch verb for [`AtomicCommitVerb::Rename`].
    #[verin(wire = "rename")]
    Rename,
    /// Lowercase branch verb for [`AtomicCommitVerb::Refactor`].
    #[verin(wire = "refactor")]
    Refactor,
    /// Lowercase branch verb for [`AtomicCommitVerb::Change`].
    #[verin(wire = "change")]
    Change,
    /// Lowercase branch verb for [`AtomicCommitVerb::Add`].
    #[verin(wire = "add")]
    Add,
    /// Lowercase branch verb for [`AtomicCommitVerb::Upgrade`].
    #[verin(wire = "upgrade")]
    Upgrade,
    /// Lowercase branch verb for [`AtomicCommitVerb::Downgrade`].
    #[verin(wire = "downgrade")]
    Downgrade,
}

mod pr_cli {
    /// Closed set of CLI flags recognized by `cargo xtask pr create` and `cargo xtask pr edit`.
    #[verin::closed_set]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum PrCliFlag {
        /// Pull request title (`--title <TITLE>`).
        #[verin(wire = "--title")]
        Title,
        /// Inline `## Intent` section content (`--intent <TEXT>`).
        #[verin(wire = "--intent")]
        Intent,
        /// File path for `## Intent` section content (`--intent-file <PATH>`).
        #[verin(wire = "--intent-file")]
        IntentFile,
        /// Inline `## Design` section content (`--design <TEXT>`).
        #[verin(wire = "--design")]
        Design,
        /// File path for `## Design` section content (`--design-file <PATH>`).
        #[verin(wire = "--design-file")]
        DesignFile,
        /// Inline optional `## Dependencies` section content (`--dependencies <TEXT>`).
        #[verin(wire = "--dependencies")]
        Dependencies,
        /// File path for optional `## Dependencies` section content (`--dependencies-file <PATH>`).
        #[verin(wire = "--dependencies-file")]
        DependenciesFile,
        /// Inline optional `## Acceptance` section content (`--acceptance <TEXT>`).
        #[verin(wire = "--acceptance")]
        Acceptance,
        /// File path for optional `## Acceptance` section content (`--acceptance-file <PATH>`).
        #[verin(wire = "--acceptance-file")]
        AcceptanceFile,
        /// Target base branch (`--base <BRANCH>`).
        #[verin(wire = "--base")]
        Base,
        /// Source head branch (`--head <BRANCH>`).
        #[verin(wire = "--head")]
        Head,
        /// Git remote name (`--remote <REMOTE>`).
        #[verin(wire = "--remote")]
        Remote,
        /// Pull request assignee (`--assignee <LOGIN>`).
        #[verin(wire = "--assignee")]
        Assignee,
        /// Create pull request as draft (`--draft`).
        #[verin(wire = "--draft")]
        Draft,
        /// Validate and preview without mutating GitHub (`--dry-run`).
        #[verin(wire = "--dry-run")]
        DryRun,
    }

    /// Closed execution mode for `cargo xtask pr create` and `cargo xtask pr edit`.
    #[verin::closed_set]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum PrExecutionMode {
        /// Validate and render locally without mutating GitHub.
        #[verin(wire = "dry-run")]
        DryRun,
        /// Validate locally and mutate GitHub.
        #[verin(wire = "live")]
        Live,
    }
}

pub use pr_cli::{PrCliFlag, PrExecutionMode};

/// Closed set of fail-closed PR text hygiene violation classes.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrHygieneViolationKind {
    /// Template HTML comment opener (`<!--`).
    #[verin(wire = "html_comment")]
    HtmlComment,
    /// Ephemeral session shorthand (such as `Choice 1`, `Option B`, or `as discussed`).
    #[verin(wire = "session_shorthand")]
    SessionShorthand,
    /// Third-person reference to the repository owner.
    #[verin(wire = "third_person_owner")]
    ThirdPersonOwner,
}

/// Typed error returned when a GitHub login violates username boundary rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvalidGitHubLoginError;

impl fmt::Display for InvalidGitHubLoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GitHub login must not start or end with `-` or contain `--`")
    }
}

impl std::error::Error for InvalidGitHubLoginError {}

/// Verus-verified bounded GitHub login characters (`1..=39` ASCII alphanumeric or `-` bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=39),
    each_char(ascii_alphanumeric | '-'),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoundedGitHubLogin(String);

/// Validated GitHub user login (`1..=39` ASCII alphanumeric or `-` bytes,
/// no leading/trailing `-`, and no `--`, verified via [`BoundedGitHubLogin`]
/// and Verus-verified [`is_valid_github_login_bytes`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitHubLogin(BoundedGitHubLogin);

impl GitHubLogin {
    /// Validate a GitHub login against bounded charset and boundary rules.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` violates length/charset bounds or starts/ends
    /// with `-` or contains `--`.
    pub fn try_new(raw: String) -> Result<Self, String> {
        let bounded = BoundedGitHubLogin::try_new(raw).map_err(|err| err.to_string())?;
        if !is_valid_github_login_bytes(bounded.as_str().as_bytes()) {
            return Err(InvalidGitHubLoginError.to_string());
        }
        Ok(Self(bounded))
    }

    /// Return the validated GitHub login string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for GitHubLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated pull request assignee (`@me` or a validated [`GitHubLogin`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PrAssignee {
    /// Assign to the authenticated `gh` user (`@me`).
    #[default]
    SelfAssignee,
    /// Assign to an explicit GitHub login.
    Login(GitHubLogin),
}

impl PrAssignee {
    /// Parse `@me` or a validated [`GitHubLogin`].
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` is neither `@me` nor a valid GitHub login.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed == "@me" {
            return Ok(Self::SelfAssignee);
        }
        GitHubLogin::try_new(trimmed.to_owned())
            .map(Self::Login)
            .map_err(|err| format!("invalid `--assignee` `{trimmed}`: {err}"))
    }

    /// Return the wire string passed to `gh pr create --assignee` or `gh pr edit --add-assignee`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::SelfAssignee => "@me",
            Self::Login(login) => login.as_str(),
        }
    }
}

impl fmt::Display for PrAssignee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed error returned when a conventional PR title scope violates scope syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvalidPrTitleScopeError;

impl fmt::Display for InvalidPrTitleScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "PR title scope must use lowercase ASCII `[a-z0-9_/-]`, start and end with `[a-z0-9]`, and avoid `//`",
        )
    }
}

impl std::error::Error for InvalidPrTitleScopeError {}

/// Verus-verified bounded conventional PR title scope characters (`1..=64` ASCII bytes).
#[verin::domain(bytes(1..=64), each_char(ascii_alphanumeric | '-' | '_' | '/'), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoundedPrTitleScope(String);

/// Validated conventional PR title scope (`1..=64` lowercase ASCII scope bytes,
/// verified via [`BoundedPrTitleScope`] and Verus-verified
/// [`is_valid_pr_title_scope_bytes`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrTitleScope(BoundedPrTitleScope);

impl PrTitleScope {
    /// Validate a conventional PR title scope.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` violates length/charset bounds, contains
    /// uppercase ASCII, has invalid edge characters, or contains `//`.
    pub fn try_new(raw: String) -> Result<Self, String> {
        let bounded = BoundedPrTitleScope::try_new(raw).map_err(|err| err.to_string())?;
        if !is_valid_pr_title_scope_bytes(bounded.as_str().as_bytes()) {
            return Err(InvalidPrTitleScopeError.to_string());
        }
        Ok(Self(bounded))
    }

    /// Return the validated scope text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for PrTitleScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Closed, Verus-verified vocabulary of 32 lowercase imperative opening verbs
/// for conventional pull request titles (`type(scope): <verb> <rest>`).
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrTitleVerb {
    /// Imperative opener `add`.
    #[verin(wire = "add")]
    Add,
    /// Imperative opener `align`.
    #[verin(wire = "align")]
    Align,
    /// Imperative opener `allow`.
    #[verin(wire = "allow")]
    Allow,
    /// Imperative opener `audit`.
    #[verin(wire = "audit")]
    Audit,
    /// Imperative opener `bind`.
    #[verin(wire = "bind")]
    Bind,
    /// Imperative opener `change`.
    #[verin(wire = "change")]
    Change,
    /// Imperative opener `clarify`.
    #[verin(wire = "clarify")]
    Clarify,
    /// Imperative opener `codify`.
    #[verin(wire = "codify")]
    Codify,
    /// Imperative opener `disable`.
    #[verin(wire = "disable")]
    Disable,
    /// Imperative opener `document`.
    #[verin(wire = "document")]
    Document,
    /// Imperative opener `downgrade`.
    #[verin(wire = "downgrade")]
    Downgrade,
    /// Imperative opener `enable`.
    #[verin(wire = "enable")]
    Enable,
    /// Imperative opener `enforce`.
    #[verin(wire = "enforce")]
    Enforce,
    /// Imperative opener `extract`.
    #[verin(wire = "extract")]
    Extract,
    /// Imperative opener `fix`.
    #[verin(wire = "fix")]
    Fix,
    /// Imperative opener `harden`.
    #[verin(wire = "harden")]
    Harden,
    /// Imperative opener `inline`.
    #[verin(wire = "inline")]
    Inline,
    /// Imperative opener `merge`.
    #[verin(wire = "merge")]
    Merge,
    /// Imperative opener `migrate`.
    #[verin(wire = "migrate")]
    Migrate,
    /// Imperative opener `move`.
    #[verin(wire = "move")]
    Move,
    /// Imperative opener `pin`.
    #[verin(wire = "pin")]
    Pin,
    /// Imperative opener `prevent`.
    #[verin(wire = "prevent")]
    Prevent,
    /// Imperative opener `refactor`.
    #[verin(wire = "refactor")]
    Refactor,
    /// Imperative opener `remove`.
    #[verin(wire = "remove")]
    Remove,
    /// Imperative opener `rename`.
    #[verin(wire = "rename")]
    Rename,
    /// Imperative opener `replace`.
    #[verin(wire = "replace")]
    Replace,
    /// Imperative opener `simplify`.
    #[verin(wire = "simplify")]
    Simplify,
    /// Imperative opener `split`.
    #[verin(wire = "split")]
    Split,
    /// Imperative opener `tighten`.
    #[verin(wire = "tighten")]
    Tighten,
    /// Imperative opener `update`.
    #[verin(wire = "update")]
    Update,
    /// Imperative opener `upgrade`.
    #[verin(wire = "upgrade")]
    Upgrade,
    /// Imperative opener `verify`.
    #[verin(wire = "verify")]
    Verify,
}

/// Verus-verified bounded single-line printable PR title description following
/// the opening [`PrTitleVerb`] (`1..=120` bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=120), printable_line, error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrTitleSummaryRest(String);

/// Validated conventional PR title imperative summary (`<= 120` single-line
/// printable bytes) composed directly from a closed Verus-verified
/// [`PrTitleVerb`] and bounded [`PrTitleSummaryRest`] without a trailing period.
///
/// Storing `verb` and `rest` as separate validated fields makes any mismatch
/// between the recorded opening verb and the rendered summary unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrTitleSummary {
    /// Closed lowercase imperative opening verb.
    verb: PrTitleVerb,
    /// Bounded single-line printable description following `<verb> `.
    rest: PrTitleSummaryRest,
}

impl PrTitleSummary {
    /// Parse a validated imperative PR title summary starting with a closed [`PrTitleVerb`].
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` exceeds `120` bytes, violates single-line
    /// printable rules, ends with a trailing period, omits the space-separated
    /// description after the verb, uses extra whitespace after the verb, or
    /// starts with a token outside [`PrTitleVerb`].
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim_ascii();
        if trimmed.is_empty() || trimmed.len() > MAX_PR_TITLE_SUMMARY_BYTES {
            return Err(format!(
                "invalid PR title summary `{raw}`: length must be 1..={MAX_PR_TITLE_SUMMARY_BYTES} bytes"
            ));
        }
        let Some((raw_verb, raw_rest)) = trimmed.split_once(' ') else {
            return Err(format!(
                "invalid PR title summary `{trimmed}`: expected `<imperative-verb> <description>`"
            ));
        };
        let verb = PrTitleVerb::parse(raw_verb).map_err(|_| {
            format!(
                "invalid PR title summary `{trimmed}`: opening token `{raw_verb}` is not a recognized lowercase imperative verb (for example `add`, `change`, `fix`, `remove`, `replace`, `update`, `harden`, or `document`)"
            )
        })?;
        if raw_rest.starts_with(char::is_whitespace) {
            return Err(format!(
                "invalid PR title summary `{trimmed}`: use a single space after opening verb `{}`",
                verb.as_str()
            ));
        }
        let rest = PrTitleSummaryRest::try_new(raw_rest.to_owned())
            .map_err(|err| format!("invalid PR title summary `{trimmed}`: {err}"))?;
        if !is_valid_pr_title_summary_parts(verb.as_str().len(), rest.as_str().as_bytes()) {
            return Err(format!("invalid PR title summary `{trimmed}`: omit any trailing period"));
        }
        Ok(Self { verb, rest })
    }

    /// Return the parsed closed imperative opening verb.
    #[must_use]
    pub const fn verb(&self) -> PrTitleVerb {
        self.verb
    }

    /// Return the validated description following the opening verb.
    #[must_use]
    pub const fn rest(&self) -> &PrTitleSummaryRest {
        &self.rest
    }
}

impl fmt::Display for PrTitleSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.verb().as_str(), self.rest().as_str())
    }
}

/// Validated conventional pull request title (`type(scope): imperative summary`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrTitle {
    /// Closed conventional commit type prefix.
    commit_type: ConventionalCommitType,
    /// Required parenthesized lowercase scope.
    scope: PrTitleScope,
    /// Imperative single-line summary without trailing period.
    summary: PrTitleSummary,
}

impl PrTitle {
    /// Return the conventional commit type prefix.
    #[must_use]
    pub const fn commit_type(&self) -> ConventionalCommitType {
        self.commit_type
    }

    /// Return the required lowercase scope.
    #[must_use]
    pub const fn scope(&self) -> &PrTitleScope {
        &self.scope
    }

    /// Return the parsed imperative opening verb.
    #[cfg(test)]
    #[must_use]
    pub const fn verb(&self) -> PrTitleVerb {
        self.summary.verb()
    }

    /// Return the imperative single-line summary.
    #[must_use]
    pub const fn summary(&self) -> &PrTitleSummary {
        &self.summary
    }

    /// Parse a strict conventional `type(scope): imperative summary` pull request title.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` does not match `type(scope): summary`, uses an
    /// unknown conventional type, has an invalid scope or summary, or contains
    /// leading/trailing whitespace around components that breaks the separator.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let Some((header, raw_summary)) = trimmed.split_once(": ") else {
            return Err(format!(
                "invalid PR title `{trimmed}`: expected conventional `type(scope): imperative summary`"
            ));
        };
        let Some((raw_type, scope_with_paren)) = header.split_once('(') else {
            return Err(format!(
                "invalid PR title `{trimmed}`: missing required `(scope)` in `type(scope): imperative summary`"
            ));
        };
        let Some(raw_scope) = scope_with_paren.strip_suffix(')') else {
            return Err(format!(
                "invalid PR title `{trimmed}`: unclosed `(scope)` in `type(scope): imperative summary`"
            ));
        };
        let commit_type = ConventionalCommitType::parse(raw_type).map_err(|_| {
            let valid: Vec<&str> =
                ConventionalCommitType::members().iter().map(|t| t.as_str()).collect();
            format!(
                "invalid PR title type `{raw_type}` in `{trimmed}`: expected one of: {}",
                valid.join(", "),
            )
        })?;
        let scope = PrTitleScope::try_new(raw_scope.to_owned())
            .map_err(|err| format!("invalid PR title scope `{raw_scope}`: {err}"))?;
        if raw_summary.starts_with(char::is_whitespace) {
            return Err(format!(
                "invalid PR title `{trimmed}`: use exactly one space after `type(scope):`"
            ));
        }
        let summary = PrTitleSummary::parse(raw_summary)?;
        Ok(Self { commit_type, scope, summary })
    }
}

impl fmt::Display for PrTitle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({}): {}", self.commit_type().as_str(), self.scope(), self.summary())
    }
}

/// Typed error returned when a lowercase kebab-case branch segment violates syntax rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvalidBranchSegmentError;

impl fmt::Display for InvalidBranchSegmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "branch segment must use lowercase ASCII `[a-z0-9-]`, start and end with `[a-z0-9]`, and avoid `--`",
        )
    }
}

impl std::error::Error for InvalidBranchSegmentError {}

/// Verus-verified bounded branch owner characters (`1..=39` ASCII alphanumeric or `-`).
#[verin::domain(bytes(1..=39), each_char(ascii_alphanumeric | '-'), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoundedBranchOwner(String);

/// Validated lowercase branch owner prefix (`1..=39` bytes, e.g. `dkubb`,
/// verified via [`BoundedBranchOwner`] and Verus-verified
/// [`is_valid_branch_segment_bytes`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BranchOwner(BoundedBranchOwner);

impl BranchOwner {
    /// Validate a lowercase kebab-case branch owner prefix.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` violates length/charset bounds or lowercase
    /// kebab-case segment rules.
    pub fn try_new(raw: String) -> Result<Self, String> {
        let bounded = BoundedBranchOwner::try_new(raw).map_err(|err| err.to_string())?;
        if !is_valid_branch_segment_bytes(bounded.as_str().as_bytes()) {
            return Err(InvalidBranchSegmentError.to_string());
        }
        Ok(Self(bounded))
    }

    /// Return the validated branch owner string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for BranchOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Verus-verified bounded branch slug characters (`1..=128` ASCII alphanumeric or `-`).
#[verin::domain(bytes(1..=128), each_char(ascii_alphanumeric | '-'), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoundedBranchSlug(String);

/// Validated lowercase kebab-case branch slug (`1..=128` bytes, verified via
/// [`BoundedBranchSlug`] and Verus-verified [`is_valid_branch_segment_bytes`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BranchSlug(BoundedBranchSlug);

impl BranchSlug {
    /// Validate a lowercase kebab-case branch slug.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` violates length/charset bounds or lowercase
    /// kebab-case segment rules.
    pub fn try_new(raw: String) -> Result<Self, String> {
        let bounded = BoundedBranchSlug::try_new(raw).map_err(|err| err.to_string())?;
        if !is_valid_branch_segment_bytes(bounded.as_str().as_bytes()) {
            return Err(InvalidBranchSegmentError.to_string());
        }
        Ok(Self(bounded))
    }

    /// Return the validated branch slug string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for BranchSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated repository pull-request branch name (`<owner>/<verb>/<slug>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoBranchName {
    /// Lowercase branch owner prefix (for example `dkubb`).
    owner: BranchOwner,
    /// Closed lowercase `atomic-changes` verb segment.
    verb: BranchVerb,
    /// Lowercase kebab-case topic slug.
    slug: BranchSlug,
}

impl RepoBranchName {
    /// Return the validated lowercase branch owner prefix.
    #[must_use]
    pub const fn owner(&self) -> &BranchOwner {
        &self.owner
    }

    /// Return the closed lowercase `atomic-changes` branch verb.
    #[must_use]
    pub const fn verb(&self) -> BranchVerb {
        self.verb
    }

    /// Return the validated lowercase kebab-case branch slug.
    #[must_use]
    pub const fn slug(&self) -> &BranchSlug {
        &self.slug
    }

    /// Parse a validated repository branch name `<owner>/<verb>/<slug>`.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` is not a valid [`GitBranchName`], does not
    /// have exactly three `/` segments, or fails owner, verb, or slug validation.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let branch = GitBranchName::try_new(raw.to_owned())
            .map_err(|err| format!("invalid branch name `{raw}`: {err}"))?;
        let parts: Vec<&str> = branch.as_str().split('/').collect();
        let [raw_owner, raw_verb, raw_slug] = parts.as_slice() else {
            return Err(format!(
                "invalid PR branch `{branch}`: expected `<owner>/<verb>/<slug>` with exactly three path segments"
            ));
        };
        let owner = BranchOwner::try_new((*raw_owner).to_owned())
            .map_err(|err| format!("invalid PR branch owner `{raw_owner}` in `{branch}`: {err}"))?;
        let verb = BranchVerb::parse(raw_verb).map_err(|_| {
            let valid: Vec<&str> = BranchVerb::members().iter().map(|v| v.as_str()).collect();
            format!(
                "invalid PR branch verb `{raw_verb}` in `{branch}`: expected one of: {}",
                valid.join(", "),
            )
        })?;
        let slug = BranchSlug::try_new((*raw_slug).to_owned())
            .map_err(|err| format!("invalid PR branch slug `{raw_slug}` in `{branch}`: {err}"))?;
        Ok(Self { owner, verb, slug })
    }
}

impl fmt::Display for RepoBranchName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.owner(), self.verb().as_str(), self.slug())
    }
}

/// Typed error returned when PR section text contains NUL or disallowed control characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvalidPrSectionControlCharError;

impl fmt::Display for InvalidPrSectionControlCharError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PR section text must not contain NUL or control characters other than LF/TAB")
    }
}

impl std::error::Error for InvalidPrSectionControlCharError {}

fn check_pr_section_control_chars(value: &str) -> Result<(), InvalidPrSectionControlCharError> {
    if is_clean_pr_section_bytes(value.as_bytes()) {
        Ok(())
    } else {
        Err(InvalidPrSectionControlCharError)
    }
}

#[expect(
    clippy::manual_range_contains,
    reason = "Verus exec blocks compare raw byte bounds directly without RangeInclusive::contains"
)]
mod pr_domain_validators {
    #[cfg(verus_keep_ghost)]
    use vstd::prelude::{Seq, int};

    verin::verus! {
        /// Maximum total UTF-8 byte length of a conventional PR title summary (`<verb> <rest>`).
        pub const MAX_PR_TITLE_SUMMARY_BYTES: usize = 120;

        /// Spec predicate: byte is lowercase ASCII `[a-z]` or ASCII digit `[0-9]`.
        pub open spec fn spec_is_lower_or_digit(b: u8) -> bool {
            (b'a' <= b && b <= b'z') || (b'0' <= b && b <= b'9')
        }

        /// Spec predicate: byte is uppercase ASCII `[A-Z]`.
        pub open spec fn spec_is_ascii_upper(b: u8) -> bool {
            b'A' <= b && b <= b'Z'
        }

        /// Spec predicate: valid GitHub login boundary rules (non-empty, no
        /// leading/trailing `-`, and no consecutive `--`).
        pub open spec fn spec_valid_github_login_bytes(bytes: Seq<u8>) -> bool {
            bytes.len() > 0
                && bytes[0] != b'-'
                && bytes[bytes.len() - 1] != b'-'
                && (forall|i: int|
                    0 <= i < bytes.len() - 1 ==> !((#[trigger] bytes[i]) == b'-' && bytes[i + 1] == b'-'))
        }

        /// Spec predicate: valid conventional PR title scope syntax (non-empty,
        /// lowercase/digit edges, no uppercase ASCII, and no `//`).
        pub open spec fn spec_valid_pr_title_scope_bytes(bytes: Seq<u8>) -> bool {
            bytes.len() > 0
                && spec_is_lower_or_digit(bytes[0])
                && spec_is_lower_or_digit(bytes[bytes.len() - 1])
                && (forall|i: int| 0 <= i < bytes.len() ==> !spec_is_ascii_upper(#[trigger] bytes[i]))
                && (forall|i: int|
                    0 <= i < bytes.len() - 1 ==> !((#[trigger] bytes[i]) == b'/' && bytes[i + 1] == b'/'))
        }

        /// Spec predicate: valid lowercase kebab-case branch segment (non-empty,
        /// no leading/trailing `-`, no uppercase ASCII, and no `--`).
        pub open spec fn spec_valid_branch_segment_bytes(bytes: Seq<u8>) -> bool {
            bytes.len() > 0
                && bytes[0] != b'-'
                && bytes[bytes.len() - 1] != b'-'
                && (forall|i: int| 0 <= i < bytes.len() ==> !spec_is_ascii_upper(#[trigger] bytes[i]))
                && (forall|i: int|
                    0 <= i < bytes.len() - 1 ==> !((#[trigger] bytes[i]) == b'-' && bytes[i + 1] == b'-'))
        }

        /// Spec predicate: byte is an ASCII control character other than LF/TAB.
        pub open spec fn spec_is_disallowed_ascii_control(b: u8) -> bool {
            (b < 0x20u8 && b != b'\n' && b != b'\t') || b == 0x7fu8
        }

        /// Spec predicate: adjacent UTF-8 bytes encode a Unicode C1 control (`U+0080..=U+009F`).
        pub open spec fn spec_is_c1_control_pair(b0: u8, b1: u8) -> bool {
            b0 == 0xc2u8 && 0x80u8 <= b1 && b1 <= 0x9fu8
        }

        /// Spec predicate: UTF-8 byte sequence contains zero NUL or Unicode
        /// `Cc` control characters other than LF and TAB.
        pub open spec fn spec_pr_section_bytes_clean(bytes: Seq<u8>) -> bool {
            (forall|i: int|
                0 <= i < bytes.len() ==> !spec_is_disallowed_ascii_control(#[trigger] bytes[i]))
                && (forall|i: int|
                    0 <= i < bytes.len() - 1
                        ==> !spec_is_c1_control_pair(#[trigger] bytes[i], bytes[i + 1]))
        }

        /// Verus-verified GitHub login boundary validator.
        #[must_use]
        pub fn is_valid_github_login_bytes(bytes: &[u8]) -> (ok: bool)
            ensures
                ok == spec_valid_github_login_bytes(bytes@),
        {
            if bytes.is_empty() || bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
                return false;
            }
            let last_idx = bytes.len() - 1;
            let mut i: usize = 0;
            while i < last_idx
                invariant
                    i <= last_idx,
                    last_idx + 1 == bytes.len(),
                    forall|j: int|
                        0 <= j < i as int
                            ==> !((#[trigger] bytes@[j]) == b'-' && bytes@[j + 1] == b'-'),
                decreases last_idx - i,
            {
                if bytes[i] == b'-' && bytes[i + 1] == b'-' {
                    return false;
                }
                i += 1;
            }
            true
        }

        /// Verus-verified conventional PR title scope syntax validator.
        #[must_use]
        pub fn is_valid_pr_title_scope_bytes(bytes: &[u8]) -> (ok: bool)
            ensures
                ok == spec_valid_pr_title_scope_bytes(bytes@),
        {
            if bytes.is_empty() {
                return false;
            }
            let first = bytes[0];
            let last = bytes[bytes.len() - 1];
            let first_ok = (b'a' <= first && first <= b'z') || (b'0' <= first && first <= b'9');
            let last_ok = (b'a' <= last && last <= b'z') || (b'0' <= last && last <= b'9');
            if !first_ok || !last_ok {
                return false;
            }
            let mut i: usize = 0;
            while i < bytes.len()
                invariant
                    i <= bytes.len(),
                    forall|j: int| 0 <= j < i as int ==> !spec_is_ascii_upper(#[trigger] bytes@[j]),
                    forall|j: int|
                        0 <= j < i as int && j + 1 < bytes@.len()
                            ==> !((#[trigger] bytes@[j]) == b'/' && bytes@[j + 1] == b'/'),
                decreases bytes.len() - i,
            {
                let b = bytes[i];
                if b'A' <= b && b <= b'Z' {
                    return false;
                }
                if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'/' {
                    return false;
                }
                i += 1;
            }
            true
        }

        /// Verus-verified lowercase kebab-case branch segment validator.
        #[must_use]
        pub fn is_valid_branch_segment_bytes(bytes: &[u8]) -> (ok: bool)
            ensures
                ok == spec_valid_branch_segment_bytes(bytes@),
        {
            if bytes.is_empty() || bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
                return false;
            }
            let mut i: usize = 0;
            while i < bytes.len()
                invariant
                    i <= bytes.len(),
                    forall|j: int| 0 <= j < i as int ==> !spec_is_ascii_upper(#[trigger] bytes@[j]),
                    forall|j: int|
                        0 <= j < i as int && j + 1 < bytes@.len()
                            ==> !((#[trigger] bytes@[j]) == b'-' && bytes@[j + 1] == b'-'),
                decreases bytes.len() - i,
            {
                let b = bytes[i];
                if b'A' <= b && b <= b'Z' {
                    return false;
                }
                if i + 1 < bytes.len() && b == b'-' && bytes[i + 1] == b'-' {
                    return false;
                }
                i += 1;
            }
            true
        }

        /// Verus-verified combined byte-length and no-trailing-period validator
        /// for `PrTitleSummary` (`<verb> <rest>`).
        #[must_use]
        pub fn is_valid_pr_title_summary_parts(verb_len: usize, rest_bytes: &[u8]) -> (ok: bool)
            ensures
                ok <==> (
                    rest_bytes@.len() > 0
                        && (verb_len as int) + 1 + (rest_bytes@.len() as int)
                            <= MAX_PR_TITLE_SUMMARY_BYTES as int
                        && rest_bytes@[rest_bytes@.len() - 1] != b'.'
                ),
        {
            if rest_bytes.is_empty()
                || verb_len > MAX_PR_TITLE_SUMMARY_BYTES
                || rest_bytes.len() > MAX_PR_TITLE_SUMMARY_BYTES
            {
                return false;
            }
            verb_len + 1 + rest_bytes.len() <= MAX_PR_TITLE_SUMMARY_BYTES
                && rest_bytes[rest_bytes.len() - 1] != b'.'
        }

        /// Verus-verified control-character filter for PR section and body UTF-8 bytes
        /// (rejecting NUL, ASCII control bytes except LF/TAB, DEL, and UTF-8 C1 controls).
        #[must_use]
        pub fn is_clean_pr_section_bytes(bytes: &[u8]) -> (ok: bool)
            ensures
                ok == spec_pr_section_bytes_clean(bytes@),
        {
            let mut i: usize = 0;
            while i < bytes.len()
                invariant
                    i <= bytes.len(),
                    forall|j: int|
                        0 <= j < i as int ==> !spec_is_disallowed_ascii_control(#[trigger] bytes@[j]),
                    forall|j: int|
                        0 <= j < i as int && j + 1 < bytes@.len()
                            ==> !spec_is_c1_control_pair(#[trigger] bytes@[j], bytes@[j + 1]),
                decreases bytes.len() - i,
            {
                let b = bytes[i];
                if (b < 0x20u8 && b != b'\n' && b != b'\t') || b == 0x7fu8 {
                    return false;
                }
                if i + 1 < bytes.len()
                    && b == 0xc2u8
                    && 0x80u8 <= bytes[i + 1]
                    && bytes[i + 1] <= 0x9fu8
                {
                    return false;
                }
                i += 1;
            }
            true
        }
    }
}

pub use pr_domain_validators::{
    MAX_PR_TITLE_SUMMARY_BYTES, is_clean_pr_section_bytes, is_valid_branch_segment_bytes,
    is_valid_github_login_bytes, is_valid_pr_title_scope_bytes, is_valid_pr_title_summary_parts,
};

/// Verus-verified bounded PR section text (`1..=32_768` trimmed UTF-8 bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=32_768), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoundedPrSectionText(String);

/// Validated non-empty PR section body content (`1..=32_768` trimmed UTF-8 bytes,
/// NUL-free and control-character-free except LF/TAB).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrSectionContent(BoundedPrSectionText);

impl PrSectionContent {
    /// Normalize CRLF line endings to LF before validating section content.
    ///
    /// # Errors
    ///
    /// Returns an error if the normalized text is empty, exceeds `32_768` bytes,
    /// or contains NUL or disallowed control characters.
    pub fn parse_multiline(raw: &str) -> Result<Self, String> {
        let normalized = raw.replace("\r\n", "\n");
        let trimmed = normalized.trim();
        let bounded = BoundedPrSectionText::try_new(trimmed.to_owned())
            .map_err(|err| format!("invalid PR section text: {err}"))?;
        check_pr_section_control_chars(bounded.as_str())
            .map_err(|err| format!("invalid PR section text: {err}"))?;
        Ok(Self(bounded))
    }

    /// Return the validated section text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for PrSectionContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Verus-verified bounded PR body text (`1..=65_536` trimmed UTF-8 bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=65_536), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoundedPrBodyText(String);

/// Validated rendered PR body text bounded to GitHub's 65,536-byte limit
/// (`1..=65_536` trimmed UTF-8 bytes via Verus-verified [`BoundedPrBodyText`],
/// NUL-free and control-character-free except LF/TAB).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrBodyText(BoundedPrBodyText);

impl PrBodyText {
    /// Validate rendered PR body bounds and disallowed control characters.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` is empty, exceeds `65_536` bytes after ASCII
    /// trimming, or contains NUL or disallowed control characters.
    pub fn try_new(raw: String) -> Result<Self, String> {
        let bounded = BoundedPrBodyText::try_new(raw).map_err(|err| err.to_string())?;
        check_pr_section_control_chars(bounded.as_str()).map_err(|err| err.to_string())?;
        Ok(Self(bounded))
    }

    /// Return the validated PR body text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for PrBodyText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured PR body inputs making missing `Intent` or `Design` unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrBodySections {
    intent: PrSectionContent,
    design: PrSectionContent,
    dependencies: Option<PrSectionContent>,
    acceptance: Option<PrSectionContent>,
}

impl PrBodySections {
    /// Construct validated structured PR body sections.
    #[must_use]
    pub const fn new(
        intent: PrSectionContent,
        design: PrSectionContent,
        dependencies: Option<PrSectionContent>,
        acceptance: Option<PrSectionContent>,
    ) -> Self {
        Self { intent, design, dependencies, acceptance }
    }

    /// Return the required `## Intent` section content.
    #[must_use]
    pub const fn intent(&self) -> &PrSectionContent {
        &self.intent
    }

    /// Return the required `## Design` section content.
    #[must_use]
    pub const fn design(&self) -> &PrSectionContent {
        &self.design
    }

    /// Return the optional `## Dependencies` section content.
    #[must_use]
    pub const fn dependencies(&self) -> Option<&PrSectionContent> {
        self.dependencies.as_ref()
    }

    /// Return the optional `## Acceptance` section content.
    #[must_use]
    pub const fn acceptance(&self) -> Option<&PrSectionContent> {
        self.acceptance.as_ref()
    }
}

mod review_threads_model {
    use std::num::NonZeroUsize;

    #[cfg(verus_keep_ghost)]
    use vstd::prelude::{int, use_type_invariant};

    verin::verus! {
        /// Maximum number of GraphQL `reviewThreads` pages fetched before failing closed.
        pub const MAX_REVIEW_THREAD_PAGES: usize = 100;

        /// Validated summary of one decoded GraphQL `reviewThreads` page fed to
        /// [`ReviewThreadPaginationState`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct ReviewThreadPageSummary {
            /// `totalCount` reported by GitHub on this page.
            pub total_count: usize,
            /// Count of newly observed distinct thread nodes on this page.
            pub page_new_nodes: usize,
            /// Count of newly observed unresolved thread nodes on this page.
            pub page_unresolved_nodes: usize,
            /// Whether GitHub reported `pageInfo.hasNextPage == true`.
            pub has_next_page: bool,
            /// Whether `pageInfo.endCursor` was non-empty and not previously seen.
            pub next_cursor_valid: bool,
        }

        /// Fail-closed reason why review-thread pagination refused to authorize merging.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ReviewThreadRefusal {
            /// State machine already terminated (completed or refused).
            AlreadyTerminated,
            /// Page reported more unresolved nodes than new distinct nodes.
            InvalidPageCounts,
            /// GitHub changed `totalCount` between pages.
            TotalCountChanged {
                /// `totalCount` observed on earlier pages.
                previous: usize,
                /// Conflicting `totalCount` observed on this page.
                current: usize,
            },
            /// Cumulative distinct nodes exceeded `totalCount` or overflowed `usize`.
            NodeCountExceedsTotal {
                /// Distinct nodes accumulated before this page.
                observed_before: usize,
                /// Distinct new nodes on this page.
                page_new_nodes: usize,
                /// `totalCount` reported by GitHub.
                total_count: usize,
            },
            /// Page reported `hasNextPage == true` without a fresh non-empty `endCursor`.
            InvalidOrRepeatedCursor,
            /// Pagination reached [`MAX_REVIEW_THREAD_PAGES`] while still requesting another page.
            PageLimitExceeded,
            /// Page reported `hasNextPage == true` after reaching `totalCount` or with zero new nodes.
            ContradictoryContinuation {
                /// Distinct nodes observed so far.
                observed: usize,
                /// `totalCount` reported by GitHub.
                total_count: usize,
            },
            /// Final page finished with fewer distinct nodes than `totalCount`.
            IncompleteCount {
                /// Distinct nodes observed across all pages.
                observed: usize,
                /// `totalCount` reported by GitHub.
                total_count: usize,
            },
            /// Pagination completed cleanly, but one or more review threads remain unresolved.
            UnresolvedThreads {
                /// Strictly positive count of unresolved review threads.
                unresolved_count: NonZeroUsize,
            },
        }

        /// Verified transition outcome for one page of GraphQL `reviewThreads` pagination.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ReviewThreadPaginationStep {
            /// Page was valid and at least one additional page remains within budget.
            Continue,
            /// Pagination completed cleanly with zero unresolved review threads.
            CompleteZeroUnresolved {
                /// Exact verified total count of resolved review threads.
                total_count: usize,
            },
            /// Pagination or thread resolution failed closed.
            Refuse(ReviewThreadRefusal),
        }

        /// Verus-verified state machine tracking paginated GitHub GraphQL `reviewThreads`
        /// completeness, `totalCount` stability, page budget, and unresolved thread counts.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct ReviewThreadPaginationState {
            pages_seen: usize,
            expected_total: Option<usize>,
            distinct_seen: usize,
            unresolved_count: usize,
            finished: bool,
            refused: bool,
        }

        impl ReviewThreadPaginationState {
            /// Internal structural invariant preserved across every pagination step.
            #[verifier::type_invariant]
            spec fn wf(self) -> bool {
                self.pages_seen <= MAX_REVIEW_THREAD_PAGES
                    && ((!self.finished && !self.refused) ==> self.pages_seen < MAX_REVIEW_THREAD_PAGES)
                    && self.unresolved_count <= self.distinct_seen
                    && match self.expected_total {
                        Some(total) => self.distinct_seen <= total,
                        None => self.pages_seen == 0 && self.distinct_seen == 0,
                    }
            }

            /// Specification view of the number of pages accepted so far.
            pub closed spec fn spec_pages_seen(self) -> usize {
                self.pages_seen
            }

            /// Specification view of the locked `totalCount`, once observed.
            pub closed spec fn spec_expected_total(self) -> Option<usize> {
                self.expected_total
            }

            /// Specification view of the cumulative distinct thread count.
            pub closed spec fn spec_distinct_seen(self) -> usize {
                self.distinct_seen
            }

            /// Specification view of the cumulative unresolved thread count.
            pub closed spec fn spec_unresolved_count(self) -> usize {
                self.unresolved_count
            }

            /// Specification view of whether pagination has reached a terminal state.
            pub closed spec fn spec_is_terminated(self) -> bool {
                self.finished || self.refused
            }

            /// Specification view of whether pagination has entered the absorbing refusal state.
            pub closed spec fn spec_is_refused(self) -> bool {
                self.refused
            }

            /// Construct a fresh initial pagination state before page 1.
            #[inline]
            #[must_use]
            pub const fn new() -> (out: Self)
                ensures
                    out.spec_pages_seen() == 0,
                    out.spec_expected_total() is None,
                    out.spec_distinct_seen() == 0,
                    out.spec_unresolved_count() == 0,
                    !out.spec_is_terminated(),
                    !out.spec_is_refused(),
            {
                Self {
                    pages_seen: 0,
                    expected_total: None,
                    distinct_seen: 0,
                    unresolved_count: 0,
                    finished: false,
                    refused: false,
                }
            }

            /// Specification predicate defining the exact conditions under which a page
            /// transition authorizes `CompleteZeroUnresolved`.
            pub open spec fn spec_step_authorizes_complete(
                prev: Self,
                page: ReviewThreadPageSummary,
            ) -> bool {
                !prev.spec_is_terminated()
                    && page.page_unresolved_nodes <= page.page_new_nodes
                    && match prev.spec_expected_total() {
                        Some(prev_total) => prev_total == page.total_count,
                        None => true,
                    }
                    && prev.spec_pages_seen() < MAX_REVIEW_THREAD_PAGES
                    && (prev.spec_distinct_seen() as int) + (page.page_new_nodes as int)
                        == (page.total_count as int)
                    && !page.has_next_page
                    && prev.spec_unresolved_count() == 0
                    && page.page_unresolved_nodes == 0
            }

            /// Advance pagination by one decoded GraphQL page, failing closed on any
            /// inconsistency, count drift, cursor failure, page cap, or unresolved thread.
            #[must_use]
            pub fn step(self, page: ReviewThreadPageSummary) -> (out: (Self, ReviewThreadPaginationStep))
                ensures
                    self.spec_is_terminated() ==> (
                        out.0.spec_is_refused()
                            && out.1 == ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::AlreadyTerminated)
                    ),
                    (out.1 == ReviewThreadPaginationStep::CompleteZeroUnresolved { total_count: page.total_count })
                        <==> Self::spec_step_authorizes_complete(self, page),
                    match out.1 {
                        ReviewThreadPaginationStep::CompleteZeroUnresolved { total_count } => {
                            total_count == page.total_count
                                && out.0.spec_is_terminated()
                                && !out.0.spec_is_refused()
                                && out.0.spec_distinct_seen() == total_count
                                && out.0.spec_unresolved_count() == 0
                                && out.0.spec_pages_seen() <= MAX_REVIEW_THREAD_PAGES
                        }
                        ReviewThreadPaginationStep::Continue => {
                            !out.0.spec_is_terminated()
                                && !out.0.spec_is_refused()
                                && page.has_next_page
                                && page.next_cursor_valid
                                && page.page_new_nodes > 0
                                && page.page_unresolved_nodes <= page.page_new_nodes
                                && (self.spec_expected_total() is None
                                    || self.spec_expected_total() == Some(page.total_count))
                                && out.0.spec_pages_seen() as int
                                    == self.spec_pages_seen() as int + 1
                                && out.0.spec_expected_total() == Some(page.total_count)
                                && out.0.spec_distinct_seen() as int
                                    == self.spec_distinct_seen() as int + page.page_new_nodes as int
                                && out.0.spec_unresolved_count() as int
                                    == self.spec_unresolved_count() as int
                                        + page.page_unresolved_nodes as int
                                && out.0.spec_distinct_seen() < page.total_count
                                && out.0.spec_pages_seen() < MAX_REVIEW_THREAD_PAGES
                        }
                        ReviewThreadPaginationStep::Refuse(_) => {
                            out.0.spec_is_terminated() && out.0.spec_is_refused()
                        }
                    },
            {
                proof {
                    use_type_invariant(&self);
                }
                let refused_unchanged = Self { refused: true, ..self };
                if self.refused || self.finished {
                    return (refused_unchanged, ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::AlreadyTerminated));
                }
                if page.page_unresolved_nodes > page.page_new_nodes {
                    return (refused_unchanged, ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::InvalidPageCounts));
                }
                match self.expected_total {
                    Some(previous) if previous != page.total_count => {
                        return (
                            refused_unchanged,
                            ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::TotalCountChanged {
                                previous,
                                current: page.total_count,
                            }),
                        );
                    }
                    _ => {}
                }
                let remaining_count = page.total_count - self.distinct_seen;
                if page.page_new_nodes > remaining_count {
                    return (
                        refused_unchanged,
                        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::NodeCountExceedsTotal {
                            observed_before: self.distinct_seen,
                            page_new_nodes: page.page_new_nodes,
                            total_count: page.total_count,
                        }),
                    );
                }

                let next_pages = self.pages_seen + 1;
                let next_distinct = self.distinct_seen + page.page_new_nodes;
                let next_unresolved = self.unresolved_count + page.page_unresolved_nodes;

                if page.has_next_page {
                    let refused_next = Self {
                        pages_seen: next_pages,
                        expected_total: Some(page.total_count),
                        distinct_seen: next_distinct,
                        unresolved_count: next_unresolved,
                        finished: false,
                        refused: true,
                    };
                    if !page.next_cursor_valid {
                        return (refused_next, ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::InvalidOrRepeatedCursor));
                    }
                    if next_pages >= MAX_REVIEW_THREAD_PAGES {
                        return (refused_next, ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::PageLimitExceeded));
                    }
                    if next_distinct >= page.total_count || page.page_new_nodes == 0 {
                        return (
                            refused_next,
                            ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::ContradictoryContinuation {
                                observed: next_distinct,
                                total_count: page.total_count,
                            }),
                        );
                    }
                    let cont = Self { refused: false, ..refused_next };
                    return (cont, ReviewThreadPaginationStep::Continue);
                }

                let finished_refused = Self {
                    pages_seen: next_pages,
                    expected_total: Some(page.total_count),
                    distinct_seen: next_distinct,
                    unresolved_count: next_unresolved,
                    finished: true,
                    refused: true,
                };
                if next_distinct != page.total_count {
                    return (
                        finished_refused,
                        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::IncompleteCount {
                            observed: next_distinct,
                            total_count: page.total_count,
                        }),
                    );
                }
                if let Some(unresolved_count) = NonZeroUsize::new(next_unresolved) {
                    return (
                        finished_refused,
                        ReviewThreadPaginationStep::Refuse(ReviewThreadRefusal::UnresolvedThreads {
                            unresolved_count,
                        }),
                    );
                }
                let completed = Self { refused: false, ..finished_refused };
                (completed, ReviewThreadPaginationStep::CompleteZeroUnresolved { total_count: page.total_count })
            }
        }

        /// Prove that a contradictory continuation (`hasNextPage == true`) can never
        /// authorize completion.
        pub proof fn lemma_review_thread_has_next_never_completes(
            prev: ReviewThreadPaginationState,
            page: ReviewThreadPageSummary,
        )
            requires
                page.has_next_page,
            ensures
                !ReviewThreadPaginationState::spec_step_authorizes_complete(prev, page),
        {
        }

        /// Prove that any unresolved thread on the current page or earlier pages prevents
        /// completion.
        pub proof fn lemma_review_thread_unresolved_never_completes(
            prev: ReviewThreadPaginationState,
            page: ReviewThreadPageSummary,
        )
            requires
                prev.spec_unresolved_count() > 0 || page.page_unresolved_nodes > 0,
            ensures
                !ReviewThreadPaginationState::spec_step_authorizes_complete(prev, page),
        {
        }

        /// Prove that once pagination has terminated (completed or refused), no further
        /// page can authorize completion.
        pub proof fn lemma_review_thread_terminated_never_completes(
            prev: ReviewThreadPaginationState,
            page: ReviewThreadPageSummary,
        )
            requires
                prev.spec_is_terminated(),
            ensures
                !ReviewThreadPaginationState::spec_step_authorizes_complete(prev, page),
        {
        }

        /// Prove that across any valid continuation step, the remaining page budget
        /// strictly decreases and any unresolved thread observed on `prev` or `page`
        /// remains recorded in `next` so no subsequent page can authorize completion.
        pub proof fn lemma_review_thread_continue_preserves_unresolved_and_progress(
            prev: ReviewThreadPaginationState,
            page: ReviewThreadPageSummary,
            next: ReviewThreadPaginationState,
            later_page: ReviewThreadPageSummary,
        )
            requires
                next.spec_pages_seen() as int == prev.spec_pages_seen() as int + 1,
                next.spec_pages_seen() < MAX_REVIEW_THREAD_PAGES,
                next.spec_unresolved_count() as int
                    == prev.spec_unresolved_count() as int + page.page_unresolved_nodes as int,
            ensures
                (MAX_REVIEW_THREAD_PAGES - next.spec_pages_seen())
                    < (MAX_REVIEW_THREAD_PAGES - prev.spec_pages_seen()),
                (prev.spec_unresolved_count() > 0 || page.page_unresolved_nodes > 0)
                    ==> (next.spec_unresolved_count() > 0
                        && !ReviewThreadPaginationState::spec_step_authorizes_complete(
                            next,
                            later_page,
                        )),
        {
        }
    }
}

pub use review_threads_model::{
    MAX_REVIEW_THREAD_PAGES, ReviewThreadPageSummary, ReviewThreadPaginationState,
    ReviewThreadPaginationStep, ReviewThreadRefusal,
};

#[cfg(test)]
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
