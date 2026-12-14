//! Gate-honest LLVM-cov coverage runner and JSON summary evaluator for `cargo xtask coverage`.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

/// Default pinned nightly toolchain supporting `cargo llvm-cov --branch`.
pub const DEFAULT_COVERAGE_TOOLCHAIN: &str = "nightly-2026-12-09";

/// Environment variable overriding the coverage toolchain for `cargo xtask coverage`.
pub const COVERAGE_TOOLCHAIN_ENV: &str = "LLVM_COV_TOOLCHAIN";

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

#[cfg(test)]
fn build_command_specs(toolchain: &str) -> (CommandSpec, CommandSpec, CommandSpec) {
    build_command_specs_with(OsStr::new("cargo"), toolchain, &[])
}

fn build_command_specs_with(
    cargo_program: &OsStr,
    toolchain: &str,
    extra_envs: &[(OsString, OsString)],
) -> (CommandSpec, CommandSpec, CommandSpec) {
    let mut envs = vec![(OsString::from("RUSTUP_TOOLCHAIN"), OsString::from(toolchain))];
    envs.extend(extra_envs.iter().cloned());
    let clean = CommandSpec {
        program: cargo_program.to_os_string(),
        args: vec![
            OsString::from("llvm-cov"),
            OsString::from("clean"),
            OsString::from("--workspace"),
        ],
        envs: envs.clone(),
    };
    let test_run = CommandSpec {
        program: cargo_program.to_os_string(),
        args: vec![
            OsString::from("llvm-cov"),
            OsString::from("nextest"),
            OsString::from("--workspace"),
            OsString::from("--all-targets"),
            OsString::from("--branch"),
            OsString::from("--no-report"),
        ],
        envs: envs.clone(),
    };
    let report = CommandSpec {
        program: cargo_program.to_os_string(),
        args: vec![
            OsString::from("llvm-cov"),
            OsString::from("report"),
            OsString::from("--json"),
            OsString::from("--summary-only"),
        ],
        envs,
    };
    (clean, test_run, report)
}

fn format_command_spec(spec: &CommandSpec) -> String {
    let rendered_args: Vec<String> =
        spec.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
    format!("{} {}", spec.program.to_string_lossy(), rendered_args.join(" "))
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
        return Err(format!("`{}` exited with {status}", format_command_spec(spec)));
    }
    Ok(())
}

fn decode_report_stdout(stdout: Vec<u8>) -> Result<String, String> {
    String::from_utf8(stdout)
        .map_err(|err| format!("`cargo llvm-cov report` emitted non-UTF-8 JSON on stdout: {err}"))
}

fn run_command_stdout(repo_root: &Path, spec: &CommandSpec) -> Result<String, String> {
    let mut command = Command::new(&spec.program);
    command.current_dir(repo_root).args(&spec.args).stdin(Stdio::inherit());
    for (k, v) in &spec.envs {
        command.env(k, v);
    }
    let output = command
        .output()
        .map_err(|err| format!("failed to spawn `{}`: {err}", spec.program.to_string_lossy()))?;
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    if !output.status.success() {
        return Err(format!("`{}` exited with {}", format_command_spec(spec), output.status));
    }
    decode_report_stdout(output.stdout)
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
    let env_override = env::var_os(COVERAGE_TOOLCHAIN_ENV);
    let mut stdout = std::io::stdout();
    run_with_cargo(
        repo_root,
        extra_args,
        env_override.as_deref(),
        OsStr::new("cargo"),
        &[],
        &mut stdout,
    )
}

fn run_with_cargo(
    repo_root: &Path,
    extra_args: &[String],
    toolchain_override: Option<&OsStr>,
    cargo_program: &OsStr,
    extra_envs: &[(OsString, OsString)],
    out: &mut impl std::io::Write,
) -> Result<(), String> {
    let mode = parse_mode(extra_args)?;
    let toolchain = resolve_coverage_toolchain(toolchain_override)?;

    let (clean_spec, test_spec, report_spec) =
        build_command_specs_with(cargo_program, &toolchain, extra_envs);

    // Clean stale `.profraw` and workspace coverage artifacts so line-number shifts
    // never skew coverage totals.
    run_command_spec(repo_root, &clean_spec)?;
    run_command_spec(repo_root, &test_spec)?;

    let json = run_command_stdout(repo_root, &report_spec)?;
    let totals = parse_llvm_cov_totals(&json)?;
    out.write_all(format_report(totals, mode, &toolchain).as_bytes())
        .map_err(|err| format!("failed to write coverage report: {err}"))?;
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

    use super::{
        AxisCounts, CoverageMode, CoverageTotals, DEFAULT_COVERAGE_TOOLCHAIN, build_command_specs,
        decode_report_stdout, evaluate_gate, format_report, parse_llvm_cov_totals, parse_mode,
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
    fn builds_clean_test_and_stdout_json_report_command_specs_without_temp_files() {
        let (clean, test_run, report) = build_command_specs(DEFAULT_COVERAGE_TOOLCHAIN);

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

        assert_eq!(test_run.program, OsString::from("cargo"));
        assert_eq!(
            test_run.args,
            vec![
                OsString::from("llvm-cov"),
                OsString::from("nextest"),
                OsString::from("--workspace"),
                OsString::from("--all-targets"),
                OsString::from("--branch"),
                OsString::from("--no-report"),
            ]
        );
        assert_eq!(test_run.envs, clean.envs);

        assert_eq!(report.program, OsString::from("cargo"));
        assert_eq!(
            report.args,
            vec![
                OsString::from("llvm-cov"),
                OsString::from("report"),
                OsString::from("--json"),
                OsString::from("--summary-only"),
            ]
        );
        assert!(!report.args.iter().any(|arg| arg == "--output-path"));
        assert_eq!(report.envs, clean.envs);
    }

    #[test]
    fn decodes_utf8_stdout_json_and_rejects_invalid_utf8_bytes() {
        assert_eq!(
            decode_report_stdout(br#"{"data":[]}"#.to_vec()),
            Ok(r#"{"data":[]}"#.to_owned())
        );
        let err = decode_report_stdout(vec![0xff, 0xfe]);
        assert!(err.as_ref().is_err_and(|msg| msg.contains("non-UTF-8")));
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

    #[cfg(unix)]
    mod subprocess_tests {
        use std::ffi::{OsStr, OsString};
        use std::fs;
        use std::io::Write as _;
        use std::os::unix::ffi::OsStrExt as _;
        use std::path::{Path, PathBuf};
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        use super::super::run_with_cargo;
        use super::sample_json;

        static TEST_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

        struct TestTempDir {
            path: PathBuf,
        }

        impl TestTempDir {
            fn new(prefix: &str) -> Result<Self, String> {
                let base = std::env::temp_dir();
                let pid = std::process::id();
                for _ in 0..64 {
                    let seq = TEST_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                    let candidate = base.join(format!("symbiote-cov-{prefix}-{pid}-{seq}"));
                    match fs::create_dir(&candidate) {
                        Ok(()) => return Ok(Self { path: candidate }),
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(err) => {
                            return Err(format!(
                                "failed to create temp dir `{}`: {err}",
                                candidate.display()
                            ));
                        }
                    }
                }
                Err(format!("exhausted temp dir candidates for `{prefix}`"))
            }

            fn write_file(&self, rel: &str, content: &str) -> Result<PathBuf, String> {
                let target = self.path.join(rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("failed to create `{}`: {err}", parent.display()))?;
                }
                fs::write(&target, content)
                    .map_err(|err| format!("failed to write `{}`: {err}", target.display()))?;
                Ok(target)
            }

            // Write and chmod the script inside a dedicated child process so the
            // parent test process never holds an open writable FD to the script
            // inode. On Linux, an open write FD in the parent can be inherited
            // across a sibling test thread's `fork()` before `execve()`, causing
            // `ETXTBSY` (`os error 26`) when executing the freshly written script.
            fn write_executable_script(&self, rel: &str, script: &str) -> Result<PathBuf, String> {
                let target = self.path.join(rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("failed to create `{}`: {err}", parent.display()))?;
                }
                let mut child = Command::new("/bin/sh")
                    .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "_"])
                    .arg(&target)
                    .stdin(Stdio::piped())
                    .spawn()
                    .map_err(|err| {
                        format!("failed to spawn script writer for `{}`: {err}", target.display())
                    })?;
                {
                    let mut stdin = child
                        .stdin
                        .take()
                        .ok_or_else(|| format!("missing piped stdin for `{}`", target.display()))?;
                    stdin.write_all(script.as_bytes()).map_err(|err| {
                        format!("failed to pipe script to `{}`: {err}", target.display())
                    })?;
                }
                let status = child.wait().map_err(|err| {
                    format!("failed to wait on script writer for `{}`: {err}", target.display())
                })?;
                if !status.success() {
                    return Err(format!(
                        "script writer for `{}` exited with {status}",
                        target.display()
                    ));
                }
                Ok(target)
            }
        }

        impl Drop for TestTempDir {
            fn drop(&mut self) {
                drop(fs::remove_dir_all(&self.path));
            }
        }

        fn install_fake_cargo(
            dir: &TestTempDir,
            json_payload: &str,
        ) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
            let repo_dir = dir.path.join("repo");
            fs::create_dir_all(&repo_dir)
                .map_err(|err| format!("failed to create `{}`: {err}", repo_dir.display()))?;
            let log_path = dir.path.join("invocations.log");
            let json_path = dir.write_file("report.json", json_payload)?;
            let script = "\
#!/bin/sh
printf '%s|%s\\n' \"$RUSTUP_TOOLCHAIN\" \"$*\" >> \"$FAKE_CARGO_LOG\"
case \"$2\" in
  clean)
    if [ \"$FAKE_CARGO_MODE\" = \"fail-clean\" ]; then
      printf 'simulated clean failure\\n' >&2
      exit 7
    fi
    exit 0
    ;;
  report)
    printf 'warning: noisy stderr that must stay separate from stdout\\n' >&2
    if [ \"$FAKE_CARGO_MODE\" = \"fail-report\" ]; then
      cat \"$FAKE_CARGO_JSON_FILE\"
      exit 9
    fi
    if [ \"$FAKE_CARGO_MODE\" = \"non-utf8-report\" ]; then
      printf '\\377\\376\\n'
      exit 0
    fi
    cat \"$FAKE_CARGO_JSON_FILE\"
    exit 0
    ;;
  nextest)
    if [ \"$FAKE_CARGO_MODE\" = \"fail-test\" ]; then
      printf 'simulated test failure\\n' >&2
      exit 8
    fi
    exit 0
    ;;
  *)
    printf 'unexpected llvm-cov subcommand: %s\\n' \"$2\" >&2
    exit 99
    ;;
esac
";
            let cargo_path = dir.write_executable_script("bin/fake-cargo", script)?;
            Ok((repo_dir, cargo_path, log_path, json_path))
        }

        fn base_envs(log_path: &Path, json_path: &Path, mode: &str) -> Vec<(OsString, OsString)> {
            vec![
                (OsString::from("FAKE_CARGO_LOG"), log_path.as_os_str().to_os_string()),
                (OsString::from("FAKE_CARGO_JSON_FILE"), json_path.as_os_str().to_os_string()),
                (OsString::from("FAKE_CARGO_MODE"), OsString::from(mode)),
            ]
        }

        #[test]
        fn executes_stages_in_order_and_separates_report_stdout_from_stderr() -> Result<(), String>
        {
            let dir = TestTempDir::new("order-stderr")?;
            let full_json = sample_json((200, 200, 0), (30, 30), (150, 150), (24, 24, 0));
            let (repo_dir, cargo_path, log_path, json_path) = install_fake_cargo(&dir, &full_json)?;
            let envs = base_envs(&log_path, &json_path, "ok");

            let mut out = Vec::new();
            let result = run_with_cargo(
                &repo_dir,
                &[],
                Some(OsStr::new("nightly-2026-12-10")),
                cargo_path.as_os_str(),
                &envs,
                &mut out,
            );
            assert_eq!(result, Ok(()));

            let rendered = String::from_utf8(out)
                .map_err(|err| format!("report output was not UTF-8: {err}"))?;
            assert!(rendered.contains("mode=strict"));
            assert!(rendered.contains("toolchain=nightly-2026-12-10"));
            assert!(rendered.contains("100.00%"));
            assert!(!rendered.contains("noisy stderr"));

            let log = fs::read_to_string(&log_path)
                .map_err(|err| format!("failed to read `{}`: {err}", log_path.display()))?;
            let lines: Vec<&str> = log.lines().collect();
            assert_eq!(
                lines,
                vec![
                    "nightly-2026-12-10|llvm-cov clean --workspace",
                    "nightly-2026-12-10|llvm-cov nextest --workspace --all-targets --branch --no-report",
                    "nightly-2026-12-10|llvm-cov report --json --summary-only",
                ]
            );
            Ok(())
        }

        #[test]
        fn propagates_nonzero_stage_exits_and_rejects_non_utf8_report_stdout() -> Result<(), String>
        {
            let full_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));

            for (mode, expected_invocations, expected_err) in [
                ("fail-clean", 1usize, "exited with"),
                ("fail-test", 2usize, "exited with"),
                ("fail-report", 3usize, "exited with"),
                ("non-utf8-report", 3usize, "non-UTF-8"),
            ] {
                let dir = TestTempDir::new(mode)?;
                let (repo_dir, cargo_path, log_path, json_path) =
                    install_fake_cargo(&dir, &full_json)?;
                let envs = base_envs(&log_path, &json_path, mode);

                let mut out = Vec::new();
                let result =
                    run_with_cargo(&repo_dir, &[], None, cargo_path.as_os_str(), &envs, &mut out);
                assert!(
                    result.as_ref().is_err_and(|msg| msg.contains(expected_err)),
                    "mode `{mode}` expected error containing `{expected_err}`, got: {result:?}"
                );
                assert!(
                    out.is_empty(),
                    "mode `{mode}` must not emit a coverage report after failure"
                );

                let log = fs::read_to_string(&log_path)
                    .map_err(|err| format!("failed to read `{}`: {err}", log_path.display()))?;
                assert_eq!(
                    log.lines().count(),
                    expected_invocations,
                    "mode `{mode}` ran unexpected number of stages: {log}"
                );
            }
            Ok(())
        }

        #[test]
        fn succeeds_without_temp_files_under_relative_non_unicode_and_missing_tmpdir()
        -> Result<(), String> {
            let full_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
            let tmpdir_cases: [(&str, OsString); 3] = [
                ("relative-dot", OsString::from(".")),
                ("non-unicode", OsStr::from_bytes(b"bad-\xff-tmpdir").to_os_string()),
                ("nonexistent", OsString::from("/nonexistent-symbiote-coverage-tmpdir")),
            ];

            for (label, tmpdir_val) in tmpdir_cases {
                let dir = TestTempDir::new(label)?;
                let (repo_dir, cargo_path, log_path, json_path) =
                    install_fake_cargo(&dir, &full_json)?;
                let mut envs = base_envs(&log_path, &json_path, "ok");
                envs.push((OsString::from("TMPDIR"), tmpdir_val));

                let mut out = Vec::new();
                let result =
                    run_with_cargo(&repo_dir, &[], None, cargo_path.as_os_str(), &envs, &mut out);
                assert_eq!(result, Ok(()), "TMPDIR case `{label}` should succeed");

                let leftover: Vec<PathBuf> = fs::read_dir(&repo_dir)
                    .map_err(|err| format!("failed to read `{}`: {err}", repo_dir.display()))?
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .collect();
                assert!(
                    leftover.is_empty(),
                    "TMPDIR case `{label}` must not create files in repo_root: {leftover:?}"
                );
            }
            Ok(())
        }

        #[test]
        fn enforces_strict_and_report_only_gates_end_to_end() -> Result<(), String> {
            let dir = TestTempDir::new("gate-modes")?;
            let missed_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 11, 1));
            let (repo_dir, cargo_path, log_path, json_path) =
                install_fake_cargo(&dir, &missed_json)?;
            let envs = base_envs(&log_path, &json_path, "ok");

            let mut strict_out = Vec::new();
            let strict_res = run_with_cargo(
                &repo_dir,
                &[],
                None,
                cargo_path.as_os_str(),
                &envs,
                &mut strict_out,
            );
            assert!(
                strict_res
                    .as_ref()
                    .is_err_and(|msg| msg.contains("branches") && msg.contains("1 missed")),
                "expected strict mode branch-miss failure, got: {strict_res:?}"
            );
            assert!(String::from_utf8_lossy(&strict_out).contains("mode=strict"));

            let mut report_out = Vec::new();
            let report_res = run_with_cargo(
                &repo_dir,
                &["--report-only".to_owned()],
                None,
                cargo_path.as_os_str(),
                &envs,
                &mut report_out,
            );
            assert_eq!(report_res, Ok(()));
            assert!(String::from_utf8_lossy(&report_out).contains("mode=report-only"));
            Ok(())
        }

        #[test]
        fn installs_and_executes_fake_cargo_under_parallel_spawns() -> Result<(), String> {
            let full_json = sample_json((100, 100, 0), (20, 20), (80, 80), (12, 12, 0));
            let mut handles = Vec::new();
            for worker in 0..4usize {
                let payload = full_json.clone();
                handles.push(thread::spawn(move || -> Result<(), String> {
                    for iter in 0..4usize {
                        let dir = TestTempDir::new(&format!("parallel-{worker}-{iter}"))?;
                        let (repo_dir, cargo_path, log_path, json_path) =
                            install_fake_cargo(&dir, &payload)?;
                        let envs = base_envs(&log_path, &json_path, "ok");
                        let mut out = Vec::new();
                        run_with_cargo(
                            &repo_dir,
                            &[],
                            None,
                            cargo_path.as_os_str(),
                            &envs,
                            &mut out,
                        )?;
                    }
                    Ok(())
                }));
            }
            for handle in handles {
                handle
                    .join()
                    .map_err(|_| "parallel fake-cargo worker thread panicked".to_owned())??;
            }
            Ok(())
        }
    }
}
