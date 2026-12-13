//! Gate-honest LLVM-cov coverage runner and JSON summary evaluator for `cargo xtask coverage`.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

/// Default pinned nightly toolchain supporting `cargo llvm-cov --branch`.
pub const DEFAULT_COVERAGE_TOOLCHAIN: &str = "nightly-2026-12-09";

/// Environment variable overriding the coverage toolchain for `cargo xtask coverage`.
pub const COVERAGE_TOOLCHAIN_ENV: &str = "LLVM_COV_TOOLCHAIN";

static COVERAGE_REPORT_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_TEMP_REPORT_ATTEMPTS: usize = 64;

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn create_json() -> Result<Self, String> {
        Self::create_json_in(&env::temp_dir(), &COVERAGE_REPORT_COUNTER, MAX_TEMP_REPORT_ATTEMPTS)
    }

    fn create_json_in(
        base: &Path,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> Result<Self, String> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-llvm-cov-{pid}-{seq}.json"));
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!(
                        "failed to create temporary coverage report `{}`: {err}",
                        path.display()
                    ));
                }
            }
        }
        Err("failed to allocate temporary coverage JSON report path".to_owned())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.path));
    }
}

/// Execution mode for `cargo xtask coverage`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageMode {
    /// Fail non-zero if any region, function, line, or branch is missed.
    #[verin(wire = "strict")]
    Strict,
    /// Print the coverage summary without failing on missed counts.
    #[verin(wire = "report-only")]
    ReportOnly,
}

/// Coverage counts for one LLVM-cov metric axis.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AxisCounts {
    /// Total instrumented items on this axis.
    pub count: u64,
    /// Covered items on this axis.
    pub covered: u64,
    /// Missed items on this axis (`count - covered`, or `notcovered` when higher).
    pub missed: u64,
}

impl AxisCounts {
    const fn add(&mut self, other: Self) {
        self.count += other.count;
        self.covered += other.covered;
        self.missed += other.missed;
    }

    fn format_pct(self) -> String {
        if self.count == 0 {
            return "0.00% (vacuous)".to_owned();
        }
        let bps = u128::from(self.covered).saturating_mul(10_000) / u128::from(self.count);
        let whole = bps / 100;
        let frac = bps % 100;
        format!("{whole}.{frac:02}%")
    }
}

/// Four-axis workspace totals parsed from `cargo llvm-cov --branch --json --summary-only`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CoverageTotals {
    /// Region coverage totals.
    pub regions: AxisCounts,
    /// Function coverage totals.
    pub functions: AxisCounts,
    /// Line coverage totals.
    pub lines: AxisCounts,
    /// Branch coverage totals measured via nightly `--branch` instrumentation.
    pub branches: AxisCounts,
}

impl CoverageTotals {
    const fn add(&mut self, other: Self) {
        self.regions.add(other.regions);
        self.functions.add(other.functions);
        self.lines.add(other.lines);
        self.branches.add(other.branches);
    }

    const fn has_misses(self) -> bool {
        self.regions.missed > 0
            || self.functions.missed > 0
            || self.lines.missed > 0
            || self.branches.missed > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandSpec {
    program: OsString,
    args: Vec<OsString>,
    envs: Vec<(OsString, OsString)>,
}

fn build_command_specs(toolchain: &str, report_path: &Path) -> (CommandSpec, CommandSpec) {
    let envs = vec![(OsString::from("RUSTUP_TOOLCHAIN"), OsString::from(toolchain))];
    let clean = CommandSpec {
        program: OsString::from("cargo"),
        args: vec![
            OsString::from("llvm-cov"),
            OsString::from("clean"),
            OsString::from("--workspace"),
        ],
        envs: envs.clone(),
    };
    let report = CommandSpec {
        program: OsString::from("cargo"),
        args: vec![
            OsString::from("llvm-cov"),
            OsString::from("--workspace"),
            OsString::from("--all-targets"),
            OsString::from("--branch"),
            OsString::from("--json"),
            OsString::from("--summary-only"),
            OsString::from("--output-path"),
            report_path.as_os_str().to_os_string(),
        ],
        envs,
    };
    (clean, report)
}

fn run_command_spec(repo_root: &Path, spec: &CommandSpec) -> Result<(), String> {
    let mut command = Command::new(&spec.program);
    command.current_dir(repo_root).args(&spec.args).stdin(Stdio::inherit());
    for (k, v) in &spec.envs {
        command.env(k, v);
    }
    let status = command
        .status()
        .map_err(|err| format!("failed to spawn `{}`: {err}", spec.program.to_string_lossy()))?;
    if !status.success() {
        let rendered_args: Vec<String> =
            spec.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
        return Err(format!(
            "`{} {}` exited with {status}",
            spec.program.to_string_lossy(),
            rendered_args.join(" ")
        ));
    }
    Ok(())
}

/// Run `cargo xtask coverage` with stale `.profraw` cleanup, nightly `--branch`
/// instrumentation, and strict 4-axis zero-miss gating by default.
///
/// Set `LLVM_COV_TOOLCHAIN` to override the default pinned nightly toolchain.
/// Pass `--report-only` or `--allow-below` to print the 4-axis summary without
/// failing on missed counts (vacuous zero-instrumented axes still fail loudly).
///
/// # Errors
///
/// Returns an error if CLI flags or `LLVM_COV_TOOLCHAIN` are invalid,
/// `cargo llvm-cov` fails, the JSON summary cannot be parsed, any axis reports
/// zero instrumented items (including zero branches), or any axis has missed
/// coverage in strict mode.
pub fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mode = parse_mode(extra_args)?;
    let env_override = env::var_os(COVERAGE_TOOLCHAIN_ENV);
    let toolchain = resolve_coverage_toolchain(env_override.as_deref())?;

    let report_file = TempFileGuard::create_json()?;
    let (clean_spec, report_spec) = build_command_specs(&toolchain, &report_file.path);

    // Clean stale `.profraw` and workspace coverage artifacts so line-number shifts
    // never skew coverage totals.
    run_command_spec(repo_root, &clean_spec)?;
    run_command_spec(repo_root, &report_spec)?;

    let json = fs::read_to_string(&report_file.path).map_err(|err| {
        format!("failed to read coverage report `{}`: {err}", report_file.path.display())
    })?;
    let totals = parse_llvm_cov_totals(&json)?;
    print!("{}", format_report(totals, mode, &toolchain));
    evaluate_gate(totals, mode)
}

fn resolve_coverage_toolchain(override_value: Option<&OsStr>) -> Result<String, String> {
    match override_value {
        None => Ok(DEFAULT_COVERAGE_TOOLCHAIN.to_owned()),
        Some(raw_os) => {
            let raw = raw_os.to_str().ok_or_else(|| {
                format!(
                    "invalid `{COVERAGE_TOOLCHAIN_ENV}` value: expected valid UTF-8 toolchain identifier"
                )
            })?;
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.len() > 128
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(format!(
                    "invalid `{COVERAGE_TOOLCHAIN_ENV}` value `{raw}`: expected non-empty toolchain identifier"
                ));
            }
            Ok(trimmed.to_owned())
        }
    }
}

fn parse_mode(extra_args: &[String]) -> Result<CoverageMode, String> {
    match extra_args {
        [] => Ok(CoverageMode::Strict),
        [flag] if flag == "--report-only" || flag == "--allow-below" => {
            Ok(CoverageMode::ReportOnly)
        }
        _ => Err(format!(
            "unsupported coverage arguments: `{}`; expected none, `--report-only`, or `--allow-below`",
            extra_args.join(" ")
        )),
    }
}

fn evaluate_gate(totals: CoverageTotals, mode: CoverageMode) -> Result<(), String> {
    let mut vacuous = Vec::new();
    for (label, axis) in [
        ("regions", totals.regions),
        ("functions", totals.functions),
        ("lines", totals.lines),
        ("branches", totals.branches),
    ] {
        if axis.count == 0 {
            vacuous.push(format!("{label}: 0 instrumented"));
        }
    }
    if !vacuous.is_empty() {
        return Err(format!(
            "coverage gate failed: vacuous zero-count axis detected ({}); ensure a nightly toolchain supporting `--branch` is active via `{COVERAGE_TOOLCHAIN_ENV}`",
            vacuous.join(", ")
        ));
    }

    if mode == CoverageMode::ReportOnly || !totals.has_misses() {
        return Ok(());
    }

    let mut failed = Vec::new();
    for (label, axis) in [
        ("regions", totals.regions),
        ("functions", totals.functions),
        ("lines", totals.lines),
        ("branches", totals.branches),
    ] {
        if axis.missed > 0 {
            failed
                .push(format!("{label}: {} missed ({}/{})", axis.missed, axis.covered, axis.count));
        }
    }

    Err(format!(
        "coverage gate failed (pass `--report-only` or `--allow-below` for baseline inspection): {}",
        failed.join(", ")
    ))
}

fn format_report(totals: CoverageTotals, mode: CoverageMode, toolchain: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== WORKSPACE COVERAGE SUMMARY (mode={}, toolchain={toolchain}) ===",
        mode.as_str()
    );
    let _ = writeln!(
        out,
        "{:<12} {:>10} {:>10} {:>10} {:>16}",
        "Axis", "Total", "Covered", "Missed", "Cover"
    );
    let _ = writeln!(out, "{}", "-".repeat(62));
    for (name, axis) in [
        ("Regions", totals.regions),
        ("Functions", totals.functions),
        ("Lines", totals.lines),
        ("Branches", totals.branches),
    ] {
        let _ = writeln!(
            out,
            "{name:<12} {:>10} {:>10} {:>10} {:>16}",
            axis.count,
            axis.covered,
            axis.missed,
            axis.format_pct(),
        );
    }
    out
}

fn parse_llvm_cov_totals(json: &str) -> Result<CoverageTotals, String> {
    let root = JsonParser::new(json).parse_document()?;
    let root_obj = root
        .as_object()
        .ok_or_else(|| "expected JSON object at root of llvm-cov export".to_owned())?;
    let data = root_obj
        .get("data")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "missing `data` array in llvm-cov JSON summary".to_owned())?;
    if data.is_empty() {
        return Err("llvm-cov JSON summary `data` array is empty".to_owned());
    }

    let mut combined = CoverageTotals::default();
    for entry in data {
        let entry_obj = entry
            .as_object()
            .ok_or_else(|| "expected JSON object in llvm-cov `data` entry".to_owned())?;
        let totals_obj = entry_obj
            .get("totals")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| "missing `totals` object in llvm-cov `data` entry".to_owned())?;
        let parsed = CoverageTotals {
            regions: parse_axis(totals_obj, "regions")?,
            functions: parse_axis(totals_obj, "functions")?,
            lines: parse_axis(totals_obj, "lines")?,
            branches: parse_axis(totals_obj, "branches")?,
        };
        combined.add(parsed);
    }
    Ok(combined)
}

fn parse_axis(totals_obj: &BTreeMap<String, JsonValue>, key: &str) -> Result<AxisCounts, String> {
    let axis_obj = totals_obj
        .get(key)
        .and_then(JsonValue::as_object)
        .ok_or_else(|| format!("missing `{key}` object in llvm-cov `totals`"))?;
    let count = parse_u64_field(axis_obj, key, "count")?;
    let covered = parse_u64_field(axis_obj, key, "covered")?;
    if covered > count {
        return Err(format!("invalid `{key}` totals: covered ({covered}) exceeds count ({count})"));
    }
    let derived_missed = count - covered;
    let missed = match axis_obj.get("notcovered") {
        Some(raw) => {
            let notcovered = raw.as_u64().ok_or_else(|| {
                format!("invalid non-integer `{key}.notcovered` in llvm-cov JSON")
            })?;
            derived_missed.max(notcovered)
        }
        None => derived_missed,
    };
    Ok(AxisCounts { count, covered, missed })
}

fn parse_u64_field(
    obj: &BTreeMap<String, JsonValue>,
    axis: &str,
    field: &str,
) -> Result<u64, String> {
    obj.get(field)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| format!("missing or non-integer `{axis}.{field}` in llvm-cov JSON"))
}

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool,
    Int(u64),
    Float,
    Str,
    Array(Vec<Self>),
    Object(BTreeMap<String, Self>),
}

impl JsonValue {
    const fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    const fn as_object(&self) -> Option<&BTreeMap<String, Self>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    const fn new(src: &'a str) -> Self {
        Self { src, bytes: src.as_bytes(), pos: 0 }
    }

    fn parse_document(mut self) -> Result<JsonValue, String> {
        let value = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("unexpected trailing content at byte {}", self.pos));
        }
        Ok(value)
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        let &ch =
            self.bytes.get(self.pos).ok_or_else(|| "unexpected end of JSON input".to_owned())?;
        match ch {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => {
                drop(self.parse_string()?);
                Ok(JsonValue::Str)
            }
            b't' => self.consume_literal(b"true", JsonValue::Bool),
            b'f' => self.consume_literal(b"false", JsonValue::Bool),
            b'n' => self.consume_literal(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(format!("unexpected JSON token `{}` at byte {}", ch as char, self.pos)),
        }
    }

    fn consume_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid JSON literal at byte {}", self.pos))
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(format!("expected `:` after object key at byte {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            drop(map.insert(key, val));
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => {
                    return Err(format!(
                        "expected `,` or `}}` in JSON object at byte {}",
                        self.pos
                    ));
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected `,` or `]` in JSON array at byte {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(format!("expected string at byte {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let &esc = self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "unterminated string escape in JSON".to_owned())?;
                match esc {
                    b'"' | b'\\' | b'/' => {
                        out.push(esc as char);
                        self.pos += 1;
                    }
                    b'b' => {
                        out.push('\u{0008}');
                        self.pos += 1;
                    }
                    b'f' => {
                        out.push('\u{000C}');
                        self.pos += 1;
                    }
                    b'n' => {
                        out.push('\n');
                        self.pos += 1;
                    }
                    b'r' => {
                        out.push('\r');
                        self.pos += 1;
                    }
                    b't' => {
                        out.push('\t');
                        self.pos += 1;
                    }
                    b'u' => {
                        if self.pos + 5 > self.bytes.len() {
                            return Err("truncated unicode escape in JSON string".to_owned());
                        }
                        self.pos += 5;
                        out.push('\u{FFFD}');
                    }
                    _ => return Err(format!("invalid JSON escape `\\{}`", esc as char)),
                }
                continue;
            }
            let ch = self.src[self.pos..]
                .chars()
                .next()
                .ok_or_else(|| "unexpected end of UTF-8 string".to_owned())?;
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        let mut is_float_or_neg = false;
        if self.bytes.get(self.pos) == Some(&b'-') {
            is_float_or_neg = true;
            self.pos += 1;
        }
        let digits_start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == digits_start {
            return Err(format!("invalid JSON number at byte {start}"));
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            is_float_or_neg = true;
            self.pos += 1;
            let frac_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(format!("invalid fractional JSON number at byte {start}"));
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            is_float_or_neg = true;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(format!("invalid exponent in JSON number at byte {start}"));
            }
        }
        if is_float_or_neg {
            return Ok(JsonValue::Float);
        }
        let raw = &self.src[start..self.pos];
        raw.parse::<u64>()
            .map(JsonValue::Int)
            .map_err(|err| format!("invalid integer `{raw}` at byte {start}: {err}"))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        AxisCounts, CoverageMode, CoverageTotals, DEFAULT_COVERAGE_TOOLCHAIN, TempFileGuard,
        build_command_specs, evaluate_gate, format_report, parse_llvm_cov_totals, parse_mode,
        resolve_coverage_toolchain,
    };

    fn sample_json(
        regions: (u64, u64, u64),
        functions: (u64, u64),
        lines: (u64, u64),
        branches: (u64, u64, u64),
    ) -> String {
        format!(
            r#"{{
                "data": [{{
                    "files": [{{
                        "filename": "crates/demo/src/\"totals\".rs",
                        "summary": {{}}
                    }}],
                    "totals": {{
                        "regions": {{"count": {}, "covered": {}, "notcovered": {}, "percent": 100.0}},
                        "functions": {{"count": {}, "covered": {}, "percent": 100.0}},
                        "lines": {{"count": {}, "covered": {}, "percent": 100.0}},
                        "branches": {{"count": {}, "covered": {}, "notcovered": {}, "percent": 0.0}}
                    }}
                }}],
                "type": "llvm.coverage.json.export",
                "version": "3.1.0"
            }}"#,
            regions.0,
            regions.1,
            regions.2,
            functions.0,
            functions.1,
            lines.0,
            lines.1,
            branches.0,
            branches.1,
            branches.2,
        )
    }

    #[test]
    fn parses_strict_and_report_only_modes_and_rejects_unknown_flags() {
        assert_eq!(parse_mode(&[]), Ok(CoverageMode::Strict));
        assert_eq!(parse_mode(&["--report-only".to_owned()]), Ok(CoverageMode::ReportOnly));
        assert_eq!(parse_mode(&["--allow-below".to_owned()]), Ok(CoverageMode::ReportOnly));
        assert!(parse_mode(&["--unknown".to_owned()]).is_err());
        assert!(parse_mode(&["--report-only".to_owned(), "--extra".to_owned()]).is_err());
    }

    #[test]
    fn resolves_default_pinned_nightly_toolchain_and_validates_overrides() {
        assert_eq!(resolve_coverage_toolchain(None), Ok(DEFAULT_COVERAGE_TOOLCHAIN.to_owned()));
        assert_eq!(
            resolve_coverage_toolchain(Some(OsStr::new("nightly-2026-11-01"))),
            Ok("nightly-2026-11-01".to_owned())
        );
        assert!(resolve_coverage_toolchain(Some(OsStr::new(""))).is_err());
        assert!(resolve_coverage_toolchain(Some(OsStr::new("   "))).is_err());
        assert!(resolve_coverage_toolchain(Some(OsStr::new("nightly bad"))).is_err());
        assert!(resolve_coverage_toolchain(Some(OsStr::new("nightly/evil"))).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let invalid_utf8 = OsStr::from_bytes(b"nightly-\xff");
            let err = resolve_coverage_toolchain(Some(invalid_utf8));
            assert!(err.as_ref().is_err_and(|msg| msg.contains("UTF-8")));
        }
    }

    #[test]
    fn builds_clean_and_branch_coverage_command_specs_preserving_osstr_paths() {
        let report_path = Path::new("/tmp/coverage-report.json");
        let (clean, report) = build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN, report_path);

        assert_eq!(clean.program, OsString::from("cargo"));
        assert_eq!(
            clean.args,
            vec![
                OsString::from("llvm-cov"),
                OsString::from("clean"),
                OsString::from("--workspace"),
            ]
        );
        assert_eq!(
            clean.envs,
            vec![(OsString::from("RUSTUP_TOOLCHAIN"), OsString::from(DEFAULT_COVERAGE_TOOLCHAIN),)]
        );

        assert_eq!(report.program, OsString::from("cargo"));
        assert_eq!(
            report.args,
            vec![
                OsString::from("llvm-cov"),
                OsString::from("--workspace"),
                OsString::from("--all-targets"),
                OsString::from("--branch"),
                OsString::from("--json"),
                OsString::from("--summary-only"),
                OsString::from("--output-path"),
                OsString::from("/tmp/coverage-report.json"),
            ]
        );
        assert_eq!(report.envs, clean.envs);

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let raw_bytes = b"/tmp/symbiote-cov-\xff.json";
            let non_utf8_path = Path::new(OsStr::from_bytes(raw_bytes));
            let (_, non_utf8_report) = build_command_specs("nightly-2026-12-09", non_utf8_path);
            assert_eq!(
                non_utf8_report.args.last().map(OsString::as_os_str),
                Some(non_utf8_path.as_os_str())
            );
        }
    }

    #[test]
    fn passes_strict_gate_when_all_four_axes_are_non_vacuous_and_have_zero_misses()
    -> Result<(), String> {
        let nightly_full = sample_json((488, 488, 0), (58, 58), (286, 286), (42, 42, 0));
        let totals = parse_llvm_cov_totals(&nightly_full)?;
        assert_eq!(
            totals,
            CoverageTotals {
                regions: AxisCounts { count: 488, covered: 488, missed: 0 },
                functions: AxisCounts { count: 58, covered: 58, missed: 0 },
                lines: AxisCounts { count: 286, covered: 286, missed: 0 },
                branches: AxisCounts { count: 42, covered: 42, missed: 0 },
            }
        );
        assert_eq!(evaluate_gate(totals, CoverageMode::Strict), Ok(()));

        let rendered = format_report(totals, CoverageMode::Strict, DEFAULT_COVERAGE_TOOLCHAIN);
        assert!(rendered.contains("mode=strict"));
        assert!(rendered.contains(DEFAULT_COVERAGE_TOOLCHAIN));
        assert!(rendered.contains("100.00%"));
        assert!(rendered.contains("42"));
        assert!(!rendered.contains("vacuous"));
        Ok(())
    }

    #[test]
    fn rejects_vacuous_zero_count_axes_loudly_in_both_strict_and_report_only_modes()
    -> Result<(), String> {
        let cases = [
            ("regions", sample_json((0, 0, 0), (20, 20), (80, 80), (10, 10, 0))),
            ("functions", sample_json((100, 100, 0), (0, 0), (80, 80), (10, 10, 0))),
            ("lines", sample_json((100, 100, 0), (20, 20), (0, 0), (10, 10, 0))),
            ("branches", sample_json((100, 100, 0), (20, 20), (80, 80), (0, 0, 0))),
        ];

        for (axis_name, payload) in cases {
            let totals = parse_llvm_cov_totals(&payload)?;
            for mode in [CoverageMode::Strict, CoverageMode::ReportOnly] {
                let err = evaluate_gate(totals, mode);
                assert!(
                    err.as_ref().is_err_and(|msg| msg.contains("vacuous")
                        && msg.contains(axis_name)
                        && msg.contains("0 instrumented")),
                    "expected vacuous failure for {axis_name} in mode={mode:?}, got: {err:?}"
                );
            }
            let rendered = format_report(totals, CoverageMode::ReportOnly, "nightly-2026-12-09");
            assert!(rendered.contains("0.00% (vacuous)"));
        }
        Ok(())
    }

    #[test]
    fn fails_strict_gate_on_single_miss_in_any_axis_and_allows_report_only() -> Result<(), String> {
        let cases = [
            ("regions", sample_json((100, 99, 1), (20, 20), (80, 80), (10, 10, 0))),
            ("functions", sample_json((100, 100, 0), (20, 19), (80, 80), (10, 10, 0))),
            ("lines", sample_json((100, 100, 0), (20, 20), (80, 79), (10, 10, 0))),
            ("branches", sample_json((100, 100, 0), (20, 20), (80, 80), (10, 9, 1))),
        ];

        for (axis_name, payload) in cases {
            let totals = parse_llvm_cov_totals(&payload)?;
            let err = evaluate_gate(totals, CoverageMode::Strict);
            assert!(
                err.as_ref().is_err_and(|msg| msg.contains(axis_name) && msg.contains("1 missed")),
                "expected strict failure for missed {axis_name}, got: {err:?}"
            );
            assert_eq!(evaluate_gate(totals, CoverageMode::ReportOnly), Ok(()));
        }
        Ok(())
    }

    #[test]
    fn rejects_malformed_or_inconsistent_llvm_cov_json() {
        assert!(parse_llvm_cov_totals("").is_err());
        assert!(parse_llvm_cov_totals("[]").is_err());
        assert!(parse_llvm_cov_totals(r#"{"data":[]}"#).is_err());
        assert!(parse_llvm_cov_totals(r#"{"data":[{}]}"#).is_err());
        assert!(
            parse_llvm_cov_totals(r#"{"data":[{"totals":{"regions":{"count":1,"covered":1}}}]}"#)
                .is_err()
        );
        let covered_gt_count = sample_json((10, 11, 0), (5, 5), (5, 5), (0, 0, 0));
        assert!(parse_llvm_cov_totals(&covered_gt_count).is_err());
    }

    #[test]
    fn temp_report_guard_preserves_preexisting_file_on_collision_and_drop() -> Result<(), String> {
        struct SandboxDir(PathBuf);
        impl Drop for SandboxDir {
            fn drop(&mut self) {
                drop(fs::remove_dir_all(&self.0));
            }
        }

        static SANDBOX_COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let base = std::env::temp_dir();
        let mut sandbox_path = None;
        for _ in 0..64 {
            let seq = SANDBOX_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("symbiote-cov-guard-sandbox-{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => {
                    sandbox_path = Some(candidate);
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.to_string()),
            }
        }
        let sandbox = SandboxDir(
            sandbox_path.ok_or_else(|| "failed to allocate exclusive sandbox dir".to_owned())?,
        );

        let colliding = sandbox.0.join(format!("symbiote-llvm-cov-{pid}-0.json"));
        fs::write(&colliding, b"existing report marker").map_err(|err| err.to_string())?;

        // 1. Exhausted retry budget: pre-existing file is neither truncated nor deleted.
        assert!(TempFileGuard::create_json_in(&sandbox.0, &AtomicU64::new(0), 1).is_err());
        assert_eq!(fs::read_to_string(&colliding).ok().as_deref(), Some("existing report marker"));

        // 2. Retry succeeds past colliding path: owned report is cleaned on drop, colliding intact.
        let owned = TempFileGuard::create_json_in(&sandbox.0, &AtomicU64::new(0), 4)?;
        let owned_path = owned.path.clone();
        assert_ne!(owned_path, colliding);
        fs::write(&owned_path, b"owned payload").map_err(|err| err.to_string())?;
        drop(owned);
        assert!(!owned_path.exists());
        assert_eq!(fs::read_to_string(&colliding).ok().as_deref(), Some("existing report marker"));
        Ok(())
    }
}
