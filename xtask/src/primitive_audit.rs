//! Self-hosted `ast-grep` primitive-obsession auditor for `cargo xtask primitive-audit`.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex_lite::Regex;

use crate::domain::{AuditRuleId, GateKind, SourceColumnNumber, SourceLineNumber};
use crate::runner::NullStdinCommand;

static SHORT_DIAGNOSTIC_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^(.{1,4096}?):([0-9]{1,10}):([0-9]{1,10}): ([A-Za-z]{1,16})\[([^\]]{1,128})\]: (.{0,4096})$")
        .expect("SHORT_DIAGNOSTIC_LINE_RE must compile")
});

/// Execution mode for `cargo xtask primitive-audit`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditMode {
    /// Print the structured summary report and exit successfully even when findings exist.
    #[verin(wire = "report")]
    Report,
    /// Print the structured summary report and fail when any finding is detected.
    #[verin(wire = "strict")]
    Strict,
}

/// Severity emitted by an `ast-grep` rule diagnostic.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagnosticSeverity {
    /// Error-level rule match.
    #[verin(wire = "error")]
    Error,
    /// Warning-level rule match.
    #[verin(wire = "warning")]
    Warning,
    /// Info-level rule match.
    #[verin(wire = "info")]
    Info,
    /// Hint-level rule match.
    #[verin(wire = "hint")]
    Hint,
}

/// Single parsed `ast-grep` finding from `--report-style=short`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    file: String,
    line: SourceLineNumber,
    column: SourceColumnNumber,
    severity: DiagnosticSeverity,
    rule_id: AuditRuleId,
    message: String,
}

impl Finding {
    /// Extract the owning workspace crate or app name from `self.file`.
    #[must_use]
    pub fn crate_name(&self) -> &str {
        crate_name_from_path(&self.file)
    }
}

/// Aggregated counts and deterministic report data for a primitive-obsession scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditSummary {
    total: usize,
    by_severity: BTreeMap<DiagnosticSeverity, usize>,
    by_rule: BTreeMap<AuditRuleId, usize>,
    by_crate: BTreeMap<String, usize>,
}

/// Structured constraint provenance for the boundary and structural exemptions
/// encoded in `rules/ast-grep/primitive-obsession.yml`.
pub(crate) const PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS:
    &[crate::verify_checks::AllowlistProvenanceDescriptor] = &[
    crate::verify_checks::AllowlistProvenanceDescriptor {
        name: "gateway-envelope-dto-exemption",
        source_file: "rules/ast-grep/primitive-obsession.yml",
        origin_task: "T-SDLC-RATCHET-W2",
        enforcement_owner: "cargo xtask primitive-audit (active)",
        revisit_when: "wire DTO serialization moves to generated schema types or boundary modules are isolated in a dedicated wire crate",
    },
    crate::verify_checks::AllowlistProvenanceDescriptor {
        name: "error-struct-enum-exemption",
        source_file: "rules/ast-grep/primitive-obsession.yml",
        origin_task: "T-SDLC-RATCHET-W2",
        enforcement_owner: "cargo xtask primitive-audit (active)",
        revisit_when: "all diagnostic error payloads wrap counters and offsets in bounded verin types and inner crates pass primitive-audit --strict",
    },
    crate::verify_checks::AllowlistProvenanceDescriptor {
        name: "standard-trait-impl-exemption",
        source_file: "rules/ast-grep/primitive-obsession.yml",
        origin_task: "T-AUDIT-VERIN",
        enforcement_owner: "cargo xtask primitive-audit (active)",
        revisit_when: "standard Rust and serde trait signatures no longer require raw &str or String parameters",
    },
    crate::verify_checks::AllowlistProvenanceDescriptor {
        name: "test-and-verin-macro-exemption",
        source_file: "rules/ast-grep/primitive-obsession.yml",
        origin_task: "T-AUDIT-VERIN",
        enforcement_owner: "cargo xtask primitive-audit (active)",
        revisit_when: "verin macro inner representations or test fixtures no longer declare raw primitive fields",
    },
];

/// Run `cargo xtask primitive-audit` against `crates/`, `apps/`, and `xtask/src/`.
///
/// # Errors
///
/// Returns an error if arguments are invalid, `ast-grep` cannot be located or
/// executed, config files are missing, or `--strict` is active with findings.
pub fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let env_bin = env::var("AST_GREP_BIN").ok();
    let path_env = env::var_os("PATH");
    let mut stdout = io::stdout();
    run_with(repo_root, extra_args, env_bin.as_deref(), path_env.as_deref(), &mut stdout)
}

fn run_with(
    repo_root: &Path,
    extra_args: &[String],
    env_override: Option<&str>,
    path_env: Option<&OsStr>,
    out: &mut dyn io::Write,
) -> Result<(), String> {
    let mode = parse_mode(extra_args)?;
    let config_path = repo_root.join("sgconfig.yml");
    if !config_path.is_file() {
        return Err(format!("missing ast-grep config `{}`", config_path.display()));
    }
    let rules_path = repo_root.join("rules/ast-grep/primitive-obsession.yml");
    if !rules_path.is_file() {
        return Err(format!("missing ast-grep rules `{}`", rules_path.display()));
    }

    let binary = resolve_ast_grep_bin(env_override, path_env)?;

    let scan_targets = discover_scan_targets(repo_root)?;

    let output = NullStdinCommand::new(&binary, GateKind::LocalHelper)
        .current_dir(repo_root)
        .args(["scan", "--color=never", "--report-style=short", "--config", "sgconfig.yml"])
        .args(&scan_targets)
        .run_output(&format!("failed to execute `{}`", binary.display()))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let findings = parse_short_report(&stdout)?;

    // `ast-grep scan` exits 0 when only warnings/no findings exist, and exits 1
    // when error-level diagnostics match. Any other failure (e.g. invalid rule
    // config) must surface immediately.
    let allowed_error_exit = output.status.code() == Some(1) && !findings.is_empty();
    if !output.status.success() && !allowed_error_exit {
        let detail = stderr.trim();
        return Err(format!(
            "`{} scan` failed with {}: {}",
            binary.display(),
            output.status,
            if detail.is_empty() { "no stderr output" } else { detail }
        ));
    }

    let summary = summarize(&findings);
    out.write_all(format_report(&summary, &findings, mode).as_bytes())
        .map_err(|err| format!("failed to write primitive-audit report: {err}"))?;

    evaluate_gate(&summary, mode)
}

fn parse_mode(extra_args: &[String]) -> Result<AuditMode, String> {
    match extra_args {
        [] => Ok(AuditMode::Report),
        [flag] if flag == "--strict" => Ok(AuditMode::Strict),
        _ => Err(format!(
            "unsupported primitive-audit arguments: `{}`; expected none or `--strict`",
            extra_args.join(" ")
        )),
    }
}

fn resolve_ast_grep_bin(
    env_override: Option<&str>,
    path_env: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, String> {
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    if let Some(paths) = path_env {
        for candidate_name in ["ast-grep", "sg"] {
            for dir in env::split_paths(paths) {
                let candidate = dir.join(candidate_name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }

    Err("could not find `ast-grep` or `sg` on PATH; install ast-grep or set `AST_GREP_BIN`"
        .to_owned())
}

fn discover_scan_targets(repo_root: &Path) -> Result<Vec<&'static str>, String> {
    // Scan `xtask/src` rather than `xtask` so `xtask/tests` and `xtask/target`
    // are never traversed by `ast-grep`.
    let targets: Vec<&'static str> = ["crates", "apps", "xtask/src"]
        .into_iter()
        .filter(|dir| repo_root.join(dir).is_dir())
        .collect();
    if targets.is_empty() {
        return Err("none of `crates/`, `apps/`, or `xtask/src/` directories exist".to_owned());
    }
    Ok(targets)
}

fn crate_name_from_path(raw_path: &str) -> &str {
    let normalized = raw_path.strip_prefix("./").unwrap_or(raw_path);
    let mut parts = normalized.split(['/', '\\']);
    match (parts.next(), parts.next()) {
        (Some("crates" | "apps"), Some(pkg)) if !pkg.is_empty() => pkg,
        (Some("xtask"), _) => "xtask",
        (Some(first), _) if !first.is_empty() => first,
        _ => "unknown",
    }
}

fn parse_short_report(stdout: &str) -> Result<Vec<Finding>, String> {
    let mut findings = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        findings.push(parse_short_line(line)?);
    }
    findings.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.column.cmp(&b.column))
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    Ok(findings)
}

fn parse_short_line(line: &str) -> Result<Finding, String> {
    // Expected format: `<file>:<line>:<col>: <severity>[<rule_id>]: <message>`
    let Some(caps) = SHORT_DIAGNOSTIC_LINE_RE.captures(line) else {
        return Err(format!("unrecognized ast-grep diagnostic line: `{line}`"));
    };
    let file_raw = &caps[1];
    let line_raw = &caps[2];
    let col_raw = &caps[3];
    let sev_raw = &caps[4];
    let rule_id_raw = &caps[5];
    let message = &caps[6];

    let raw_line_num = line_raw
        .parse::<NonZeroU32>()
        .map_err(|err| format!("invalid line number `{line_raw}` in `{line}`: {err}"))?;
    let line_num = SourceLineNumber::try_new(raw_line_num)
        .map_err(|err| format!("out-of-range line number `{line_raw}` in `{line}`: {err}"))?;
    let raw_col_num = col_raw
        .parse::<NonZeroU32>()
        .map_err(|err| format!("invalid column number `{col_raw}` in `{line}`: {err}"))?;
    let col_num = SourceColumnNumber::try_new(raw_col_num)
        .map_err(|err| format!("out-of-range column number `{col_raw}` in `{line}`: {err}"))?;

    let rule_id = AuditRuleId::try_new(rule_id_raw.to_owned())
        .map_err(|err| format!("invalid `[rule-id]` `{rule_id_raw}` in `{line}`: {err}"))?;
    let severity = DiagnosticSeverity::parse(sev_raw)
        .map_err(|_| format!("unknown diagnostic severity `{sev_raw}` in `{line}`"))?;

    Ok(Finding {
        file: file_raw.to_owned(),
        line: line_num,
        column: col_num,
        severity,
        rule_id,
        message: message.to_owned(),
    })
}

fn summarize(findings: &[Finding]) -> AuditSummary {
    let mut by_severity = BTreeMap::new();
    let mut by_rule = BTreeMap::new();
    let mut by_crate = BTreeMap::new();

    for finding in findings {
        *by_severity.entry(finding.severity).or_insert(0) += 1;
        *by_rule.entry(finding.rule_id.clone()).or_insert(0) += 1;
        *by_crate.entry(finding.crate_name().to_owned()).or_insert(0) += 1;
    }

    AuditSummary { total: findings.len(), by_severity, by_rule, by_crate }
}

fn format_report(summary: &AuditSummary, findings: &[Finding], mode: AuditMode) -> String {
    let mut out = String::new();
    let errors = summary.by_severity.get(&DiagnosticSeverity::Error).copied().unwrap_or(0);
    let warnings = summary.by_severity.get(&DiagnosticSeverity::Warning).copied().unwrap_or(0);

    let _ = writeln!(
        out,
        "primitive-audit (mode={}): {} findings ({} errors, {} warnings)",
        mode.as_str(),
        summary.total,
        errors,
        warnings,
    );

    if !summary.by_rule.is_empty() {
        let _ = writeln!(out, "\nFindings by rule:");
        for (rule, count) in &summary.by_rule {
            let _ = writeln!(out, "  {count:>4}  {rule}");
        }
    }

    if !summary.by_crate.is_empty() {
        let _ = writeln!(out, "\nFindings by crate:");
        for (crate_name, count) in &summary.by_crate {
            let _ = writeln!(out, "  {count:>4}  {crate_name}");
        }
    }

    if !findings.is_empty() {
        let _ = writeln!(out, "\nDiagnostics:");
        for f in findings {
            let _ = writeln!(
                out,
                "  {}:{}:{} [{}][{}] {}",
                f.file,
                f.line,
                f.column,
                f.severity.as_str(),
                f.rule_id,
                f.message,
            );
        }
    }

    out
}

fn evaluate_gate(summary: &AuditSummary, mode: AuditMode) -> Result<(), String> {
    match mode {
        AuditMode::Report => Ok(()),
        AuditMode::Strict if summary.total == 0 => Ok(()),
        AuditMode::Strict => {
            Err(format!("primitive-audit `--strict` failed with {} finding(s)", summary.total))
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests spawn local /bin/sh helper scripts to write executable fixtures"
)]
#[path = "../tests/unit/primitive_audit.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/primitive_audit.rs"]
mod proptests;
