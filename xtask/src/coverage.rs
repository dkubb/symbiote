//! Gate-honest LLVM-cov coverage runner and JSON summary evaluator for `cargo xtask coverage`.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

pub use crate::domain::{
    AxisCounts, CoverageAxis, CoverageFloor, CoverageMode, CoverageToolchain, CoverageTotals,
};

/// Default pinned nightly toolchain supporting `cargo llvm-cov --branch`.
pub const DEFAULT_COVERAGE_TOOLCHAIN: &str = "nightly-2026-12-09";

/// Environment variable overriding the coverage toolchain for `cargo xtask coverage`.
pub const COVERAGE_TOOLCHAIN_ENV: &str = "LLVM_COV_TOOLCHAIN";

/// Checked-in 4-axis coverage regression floor pinned to the `d1766bcb`
/// production-only CI measurement (`T-TEST-COVERAGE-100-BURNDOWN`).
///
/// Ratchet these missed-count limits downward whenever coverage improves.
pub const WORKSPACE_COVERAGE_FLOOR: CoverageFloor =
    CoverageFloor::from_limits(2_883, 290, 2_120, 863);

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
/// Pass `--floor` to enforce the checked-in [`WORKSPACE_COVERAGE_FLOOR`]
/// regression limits, or `--report-only` / `--allow-below` to print the 4-axis
/// summary without failing on missed counts (vacuous zero-instrumented axes
/// still fail loudly in all modes).
///
/// # Errors
///
/// Returns an error if CLI flags or `LLVM_COV_TOOLCHAIN` are invalid,
/// `cargo llvm-cov` fails, the JSON summary cannot be parsed, any axis reports
/// zero instrumented items (including zero branches), any axis exceeds
/// [`WORKSPACE_COVERAGE_FLOOR`] in `--floor` mode, or any axis has missed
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
        build_command_specs_with(cargo_program, toolchain.as_str(), extra_envs);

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

fn resolve_coverage_toolchain(override_value: Option<&OsStr>) -> Result<CoverageToolchain, String> {
    match override_value {
        None => CoverageToolchain::try_new(DEFAULT_COVERAGE_TOOLCHAIN.to_owned()).map_err(|err| {
            format!("invalid default toolchain `{DEFAULT_COVERAGE_TOOLCHAIN}`: {err}")
        }),
        Some(raw_os) => {
            let raw = raw_os.to_str().ok_or_else(|| {
                format!(
                    "invalid `{COVERAGE_TOOLCHAIN_ENV}` value: expected valid UTF-8 toolchain identifier"
                )
            })?;
            CoverageToolchain::try_new(raw.to_owned()).map_err(|err| {
                format!(
                    "invalid `{COVERAGE_TOOLCHAIN_ENV}` value `{raw}`: expected non-empty toolchain identifier ({err})"
                )
            })
        }
    }
}

fn parse_mode(extra_args: &[String]) -> Result<CoverageMode, String> {
    match extra_args {
        [] => Ok(CoverageMode::Strict),
        [flag] if flag == "--floor" => Ok(CoverageMode::Floor),
        [flag] if flag == "--report-only" || flag == "--allow-below" => {
            Ok(CoverageMode::ReportOnly)
        }
        _ => Err(format!(
            "unsupported coverage arguments: `{}`; expected none, `--floor`, `--report-only`, or `--allow-below`",
            extra_args.join(" ")
        )),
    }
}

fn evaluate_gate(totals: CoverageTotals, mode: CoverageMode) -> Result<(), String> {
    evaluate_gate_with_floor(totals, mode, WORKSPACE_COVERAGE_FLOOR)
}

fn evaluate_gate_with_floor(
    totals: CoverageTotals,
    mode: CoverageMode,
    floor: CoverageFloor,
) -> Result<(), String> {
    if !totals.is_non_vacuous() {
        let mut vacuous = Vec::new();
        for &kind in CoverageAxis::members() {
            if !totals.axis(kind).is_non_vacuous() {
                vacuous.push(format!("{}: 0 instrumented", kind.as_str()));
            }
        }
        return Err(format!(
            "coverage gate failed: vacuous zero-count axis detected ({}); ensure a nightly toolchain supporting `--branch` is active via `{COVERAGE_TOOLCHAIN_ENV}`",
            vacuous.join(", ")
        ));
    }

    match mode {
        CoverageMode::ReportOnly => Ok(()),
        CoverageMode::Floor => {
            if floor.passes_floor(totals) {
                return Ok(());
            }
            let mut regressed = Vec::new();
            for &kind in CoverageAxis::members() {
                let axis = totals.axis(kind);
                if floor.exceeds(kind, axis) {
                    regressed.push(format!(
                        "{}: {} missed > floor {} ({}/{})",
                        kind.as_str(),
                        axis.missed_count(),
                        floor.axis_limit(kind),
                        axis.covered_count(),
                        axis.total_count(),
                    ));
                }
            }
            Err(format!(
                "coverage floor gate failed (ratchet `WORKSPACE_COVERAGE_FLOOR` down when missed counts drop below the floor; pass `--report-only` for inspection): {}",
                regressed.join(", ")
            ))
        }
        CoverageMode::Strict => {
            if totals.passes_strict() {
                return Ok(());
            }
            let mut failed = Vec::new();
            for &kind in CoverageAxis::members() {
                let axis = totals.axis(kind);
                if axis.has_misses() {
                    failed.push(format!(
                        "{}: {} missed ({}/{})",
                        kind.as_str(),
                        axis.missed_count(),
                        axis.covered_count(),
                        axis.total_count()
                    ));
                }
            }
            Err(format!(
                "coverage gate failed (pass `--floor` for regression gating or `--report-only` for baseline inspection): {}",
                failed.join(", ")
            ))
        }
    }
}

fn format_report(
    totals: CoverageTotals,
    mode: CoverageMode,
    toolchain: &CoverageToolchain,
) -> String {
    format_report_with_floor(totals, mode, toolchain, WORKSPACE_COVERAGE_FLOOR)
}

fn format_report_with_floor(
    totals: CoverageTotals,
    mode: CoverageMode,
    toolchain: &CoverageToolchain,
    floor: CoverageFloor,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== WORKSPACE COVERAGE SUMMARY (mode={}, toolchain={}) ===",
        mode.as_str(),
        toolchain.as_str(),
    );
    if mode == CoverageMode::Floor {
        let _ = writeln!(
            out,
            "{:<12} {:>10} {:>10} {:>10} {:>12} {:>16}",
            "Axis", "Total", "Covered", "Missed", "Floor", "Cover"
        );
        let _ = writeln!(out, "{}", "-".repeat(75));
        for &kind in CoverageAxis::members() {
            let axis = totals.axis(kind);
            let limit = format!("<= {}", floor.axis_limit(kind));
            let _ = writeln!(
                out,
                "{:<12} {:>10} {:>10} {:>10} {:>12} {:>16}",
                kind.display_name(),
                axis.total_count(),
                axis.covered_count(),
                axis.missed_count(),
                limit,
                axis.format_pct(),
            );
        }
        if floor.can_ratchet(totals) {
            let _ = writeln!(
                out,
                "note: missed counts dropped below floor (regions={}, functions={}, lines={}, branches={}); ratchet `WORKSPACE_COVERAGE_FLOOR` down in `xtask/src/coverage.rs`.",
                totals.axis(CoverageAxis::Regions).missed_count(),
                totals.axis(CoverageAxis::Functions).missed_count(),
                totals.axis(CoverageAxis::Lines).missed_count(),
                totals.axis(CoverageAxis::Branches).missed_count(),
            );
        }
        return out;
    }
    let _ = writeln!(
        out,
        "{:<12} {:>10} {:>10} {:>10} {:>16}",
        "Axis", "Total", "Covered", "Missed", "Cover"
    );
    let _ = writeln!(out, "{}", "-".repeat(62));
    for &kind in CoverageAxis::members() {
        let axis = totals.axis(kind);
        let _ = writeln!(
            out,
            "{:<12} {:>10} {:>10} {:>10} {:>16}",
            kind.display_name(),
            axis.total_count(),
            axis.covered_count(),
            axis.missed_count(),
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
        let parsed = CoverageTotals::new(
            parse_axis(totals_obj, CoverageAxis::Regions)?,
            parse_axis(totals_obj, CoverageAxis::Functions)?,
            parse_axis(totals_obj, CoverageAxis::Lines)?,
            parse_axis(totals_obj, CoverageAxis::Branches)?,
        );
        combined = combined
            .checked_add(parsed)
            .ok_or_else(|| "llvm-cov coverage totals overflowed u64".to_owned())?;
    }
    Ok(combined)
}

fn parse_axis(
    totals_obj: &BTreeMap<String, JsonValue>,
    axis: CoverageAxis,
) -> Result<AxisCounts, String> {
    let key = axis.as_str();
    let axis_obj = totals_obj
        .get(key)
        .and_then(JsonValue::as_object)
        .ok_or_else(|| format!("missing `{key}` object in llvm-cov `totals`"))?;
    let count = parse_u64_field(axis_obj, key, "count")?;
    let covered = parse_u64_field(axis_obj, key, "covered")?;
    match axis_obj.get("notcovered") {
        Some(raw) => {
            let notcovered = raw.as_u64().ok_or_else(|| {
                format!("invalid non-integer `{key}.notcovered` in llvm-cov JSON")
            })?;
            AxisCounts::try_new(count, covered, notcovered).map_err(|err| {
                format!(
                    "invalid `{key}` totals (count={count}, covered={covered}, notcovered={notcovered}): {err}"
                )
            })
        }
        None => AxisCounts::from_count_and_covered(count, covered).ok_or_else(|| {
            format!("invalid `{key}` totals: covered ({covered}) exceeds count ({count})")
        }),
    }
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
#[path = "../tests/unit/coverage.rs"]
mod tests;
