//! Self-hosted `ast-grep` primitive-obsession auditor for `cargo xtask primitive-audit`.

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    line: usize,
    column: usize,
    severity: DiagnosticSeverity,
    rule_id: String,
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
    by_rule: BTreeMap<String, usize>,
    by_crate: BTreeMap<String, usize>,
}

/// Run `cargo xtask primitive-audit` against `crates/` and `apps/`.
///
/// # Errors
///
/// Returns an error if arguments are invalid, `ast-grep` cannot be located or
/// executed, config files are missing, or `--strict` is active with findings.
pub fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mode = parse_mode(extra_args)?;
    let config_path = repo_root.join("sgconfig.yml");
    if !config_path.is_file() {
        return Err(format!("missing ast-grep config `{}`", config_path.display()));
    }
    let rules_path = repo_root.join("rules/ast-grep/primitive-obsession.yml");
    if !rules_path.is_file() {
        return Err(format!("missing ast-grep rules `{}`", rules_path.display()));
    }

    let binary = resolve_ast_grep_bin(
        env::var("AST_GREP_BIN").ok().as_deref(),
        env::var_os("PATH").as_deref(),
    )?;

    let scan_targets: Vec<&str> =
        ["crates", "apps"].into_iter().filter(|dir| repo_root.join(dir).is_dir()).collect();
    if scan_targets.is_empty() {
        return Err("neither `crates/` nor `apps/` directory exists".to_owned());
    }

    let mut command = Command::new(&binary);
    command.current_dir(repo_root).args([
        "scan",
        "--color=never",
        "--report-style=short",
        "--config",
        "sgconfig.yml",
    ]);
    command.args(&scan_targets);

    let output = command
        .output()
        .map_err(|err| format!("failed to execute `{}`: {err}", binary.display()))?;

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
    print!("{}", format_report(&summary, &findings, mode));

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

fn crate_name_from_path(raw_path: &str) -> &str {
    let normalized = raw_path.strip_prefix("./").unwrap_or(raw_path);
    let mut parts = normalized.split(['/', '\\']);
    match (parts.next(), parts.next()) {
        (Some("crates" | "apps"), Some(pkg)) if !pkg.is_empty() => pkg,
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
    let Some((location, rest)) = line.split_once(": ") else {
        return Err(format!("unrecognized ast-grep diagnostic line: `{line}`"));
    };

    let mut loc_parts = location.rsplitn(3, ':');
    let Some(col_raw) = loc_parts.next() else {
        return Err(format!("missing column in diagnostic location: `{location}`"));
    };
    let Some(line_raw) = loc_parts.next() else {
        return Err(format!("missing line number in diagnostic location: `{location}`"));
    };
    let Some(file_raw) = loc_parts.next() else {
        return Err(format!("missing file path in diagnostic location: `{location}`"));
    };

    let line_num = line_raw
        .parse::<usize>()
        .map_err(|err| format!("invalid line number `{line_raw}` in `{line}`: {err}"))?;
    let col_num = col_raw
        .parse::<usize>()
        .map_err(|err| format!("invalid column number `{col_raw}` in `{line}`: {err}"))?;

    let Some((sev_rule, message)) = rest.split_once(": ") else {
        return Err(format!("missing rule/message separator in diagnostic: `{line}`"));
    };
    let Some((sev_raw, rule_tail)) = sev_rule.split_once('[') else {
        return Err(format!("missing `[rule-id]` in diagnostic: `{line}`"));
    };
    let Some(rule_id) = rule_tail.strip_suffix(']') else {
        return Err(format!("unterminated `[rule-id]` in diagnostic: `{line}`"));
    };
    let severity = DiagnosticSeverity::parse(sev_raw)
        .map_err(|_| format!("unknown diagnostic severity `{sev_raw}` in `{line}`"))?;

    Ok(Finding {
        file: file_raw.to_owned(),
        line: line_num,
        column: col_num,
        severity,
        rule_id: rule_id.to_owned(),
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
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{
        AuditMode, DiagnosticSeverity, crate_name_from_path, evaluate_gate, format_report,
        parse_mode, parse_short_report, resolve_ast_grep_bin, summarize,
    };

    #[test]
    fn parses_report_and_strict_modes_and_rejects_unknown_flags() {
        assert_eq!(parse_mode(&[]), Ok(AuditMode::Report));
        assert_eq!(parse_mode(&["--strict".to_owned()]), Ok(AuditMode::Strict));
        assert!(parse_mode(&["--bogus".to_owned()]).is_err());
        assert!(parse_mode(&["--strict".to_owned(), "--extra".to_owned()]).is_err());
    }

    #[test]
    fn resolves_binary_from_env_override_or_path_preferring_ast_grep() {
        let override_bin = resolve_ast_grep_bin(Some("/custom/bin/ast-grep"), None);
        assert_eq!(override_bin, Ok(std::path::PathBuf::from("/custom/bin/ast-grep")));

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp_dir = std::env::temp_dir().join(format!("symbiote-primitive-audit-{unique}"));
        assert!(fs::create_dir_all(&tmp_dir).is_ok());

        let sg_path = tmp_dir.join("sg");
        assert!(fs::write(&sg_path, b"").is_ok());
        let path_val = OsString::from(tmp_dir.as_os_str());
        assert_eq!(resolve_ast_grep_bin(Some("   "), Some(&path_val)), Ok(sg_path.clone()));

        let ast_grep_path = tmp_dir.join("ast-grep");
        assert!(fs::write(&ast_grep_path, b"").is_ok());
        assert_eq!(resolve_ast_grep_bin(None, Some(&path_val)), Ok(ast_grep_path));

        let empty_path = OsString::from("");
        assert!(resolve_ast_grep_bin(None, Some(&empty_path)).is_err());

        drop(fs::remove_dir_all(&tmp_dir));
    }

    #[test]
    fn extracts_crate_and_app_names_from_relative_paths() {
        assert_eq!(
            crate_name_from_path("crates/symbiote-kernel/src/protocol.rs"),
            "symbiote-kernel"
        );
        assert_eq!(crate_name_from_path("./apps/symbiote/src/cli.rs"), "symbiote");
        assert_eq!(crate_name_from_path("xtask/src/main.rs"), "xtask");
        assert_eq!(crate_name_from_path(""), "unknown");
    }

    #[test]
    fn parses_short_report_summarizes_and_enforces_strict_gate() {
        let sample = concat!(
            "crates/symbiote-adapter-llm/src/config.rs:118:5: error[secret-field-unredacted]: Secret field.\n",
            "apps/symbiote/src/format.rs:63:47: warning[pub-fn-bool-param]: Bool param.\n",
            "apps/symbiote/src/format.rs:86:67: warning[pub-fn-bool-param]: Bool param.\n",
        );
        let parsed = parse_short_report(sample);
        assert!(parsed.is_ok());
        if let Ok(findings) = parsed {
            assert_eq!(findings.len(), 3);
            assert_eq!(findings[0].file, "apps/symbiote/src/format.rs");
            assert_eq!(findings[0].line, 63);
            assert_eq!(findings[0].severity, DiagnosticSeverity::Warning);
            assert_eq!(findings[2].file, "crates/symbiote-adapter-llm/src/config.rs");
            assert_eq!(findings[2].severity, DiagnosticSeverity::Error);
            assert_eq!(findings[2].crate_name(), "symbiote-adapter-llm");

            let summary = summarize(&findings);
            assert_eq!(summary.total, 3);
            assert_eq!(summary.by_severity.get(&DiagnosticSeverity::Error), Some(&1));
            assert_eq!(summary.by_severity.get(&DiagnosticSeverity::Warning), Some(&2));
            assert_eq!(summary.by_rule.get("pub-fn-bool-param"), Some(&2));
            assert_eq!(summary.by_rule.get("secret-field-unredacted"), Some(&1));
            assert_eq!(summary.by_crate.get("symbiote"), Some(&2));
            assert_eq!(summary.by_crate.get("symbiote-adapter-llm"), Some(&1));

            let rendered = format_report(&summary, &findings, AuditMode::Report);
            assert!(rendered.contains("3 findings (1 errors, 2 warnings)"));
            assert!(rendered.contains("pub-fn-bool-param"));
            assert!(rendered.contains("symbiote-adapter-llm"));

            assert_eq!(evaluate_gate(&summary, AuditMode::Report), Ok(()));
            assert!(evaluate_gate(&summary, AuditMode::Strict).is_err());
        }

        let empty_summary = summarize(&[]);
        assert_eq!(evaluate_gate(&empty_summary, AuditMode::Strict), Ok(()));
        assert!(parse_short_report("malformed line without colon").is_err());
        assert!(parse_short_report("file.rs:notanumber:1: warning[id]: msg").is_err());
        assert!(parse_short_report("file.rs:1:2: unknown[id]: msg").is_err());
    }
}
