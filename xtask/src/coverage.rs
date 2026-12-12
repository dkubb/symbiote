//! Gate-honest LLVM-cov coverage runner and JSON summary evaluator for `cargo xtask coverage`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::run_status;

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
            return "100.00%".to_owned();
        }
        let bps = u128::from(self.covered).saturating_mul(10_000) / u128::from(self.count);
        let whole = bps / 100;
        let frac = bps % 100;
        format!("{whole}.{frac:02}%")
    }
}

/// Four-axis workspace totals parsed from `cargo llvm-cov --json --summary-only`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CoverageTotals {
    /// Region coverage totals.
    pub regions: AxisCounts,
    /// Function coverage totals.
    pub functions: AxisCounts,
    /// Line coverage totals.
    pub lines: AxisCounts,
    /// Branch coverage totals (zero instrumented on stable unless nightly `--branch` is active).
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

/// Run `cargo xtask coverage` with stale `.profraw` cleanup and strict zero-miss gating by default.
///
/// Pass `--report-only` or `--allow-below` to print the summary without failing on misses.
///
/// # Errors
///
/// Returns an error if CLI flags are invalid, `cargo llvm-cov` fails, the JSON
/// summary cannot be parsed, or any axis has missed coverage in strict mode.
pub fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mode = parse_mode(extra_args)?;

    // Clean stale `.profraw` and workspace coverage artifacts so line-number shifts
    // never skew coverage totals.
    run_status(repo_root, "cargo", &["llvm-cov", "clean", "--workspace"], &[])?;

    let output = Command::new("cargo")
        .current_dir(repo_root)
        .args(["llvm-cov", "--workspace", "--all-targets", "--json", "--summary-only"])
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|err| format!("failed to spawn `cargo llvm-cov`: {err}"))?;

    if !output.status.success() {
        return Err(format!(
            "`cargo llvm-cov --workspace --all-targets --json --summary-only` exited with {}",
            output.status
        ));
    }

    let stdout = String::from_utf8(output.stdout)
        .map_err(|err| format!("`cargo llvm-cov` emitted non-UTF-8 JSON stdout: {err}"))?;
    let totals = parse_llvm_cov_totals(&stdout)?;
    print!("{}", format_report(totals, mode));
    evaluate_gate(totals, mode)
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

fn format_report(totals: CoverageTotals, mode: CoverageMode) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== WORKSPACE COVERAGE SUMMARY (mode={}) ===", mode.as_str());
    let _ = writeln!(
        out,
        "{:<12} {:>10} {:>10} {:>10} {:>10}",
        "Axis", "Total", "Covered", "Missed", "Cover"
    );
    let _ = writeln!(out, "{}", "-".repeat(56));
    for (name, axis) in [
        ("Regions", totals.regions),
        ("Functions", totals.functions),
        ("Lines", totals.lines),
        ("Branches", totals.branches),
    ] {
        let cover = if name == "Branches" && axis.count == 0 {
            "- (n/a)".to_owned()
        } else {
            axis.format_pct()
        };
        let _ = writeln!(
            out,
            "{name:<12} {:>10} {:>10} {:>10} {:>10}",
            axis.count, axis.covered, axis.missed, cover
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
    use super::{
        AxisCounts, CoverageMode, CoverageTotals, evaluate_gate, format_report,
        parse_llvm_cov_totals, parse_mode,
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
    fn passes_strict_gate_when_all_axes_have_zero_misses() -> Result<(), String> {
        let stable_full = sample_json((488, 488, 0), (58, 58), (286, 286), (0, 0, 0));
        let totals = parse_llvm_cov_totals(&stable_full)?;
        assert_eq!(
            totals,
            CoverageTotals {
                regions: AxisCounts { count: 488, covered: 488, missed: 0 },
                functions: AxisCounts { count: 58, covered: 58, missed: 0 },
                lines: AxisCounts { count: 286, covered: 286, missed: 0 },
                branches: AxisCounts { count: 0, covered: 0, missed: 0 },
            }
        );
        assert_eq!(evaluate_gate(totals, CoverageMode::Strict), Ok(()));

        let rendered = format_report(totals, CoverageMode::Strict);
        assert!(rendered.contains("mode=strict"));
        assert!(rendered.contains("100.00%"));
        assert!(rendered.contains("- (n/a)"));

        let nightly_full = sample_json((100, 100, 0), (20, 20), (80, 80), (42, 42, 0));
        let nightly_totals = parse_llvm_cov_totals(&nightly_full)?;
        assert_eq!(evaluate_gate(nightly_totals, CoverageMode::Strict), Ok(()));
        assert!(format_report(nightly_totals, CoverageMode::Strict).contains("42"));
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
}
